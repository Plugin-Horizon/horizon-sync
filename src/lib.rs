//! HorizonSync as an arismoko native mod (trait mod on `mod_api`). The sync logic is the unchanged
//! `horizonsync-core` crate (`core/`, HuskSync 4.1 format, database and Redis); this file wires it
//! to hooks and host methods. `legacy_glue.rs` is the horizon-rust glue, compiled out, kept as the
//! reference for the APIs that are still missing (PORT_NOTES.md).
//!
//! Off by default. It starts only when `config/husksync-mod.toml` says `enabled = true`, and the
//! `config/horizonsync/config.toml` the game writes points at `disabled.invalid` (no database, no
//! Redis) until the operator sets the hosts. A plan with anything the engine cannot take (an item at
//! another data version, an unreadable item or attribute) is refused whole, never applied in part.

pub mod horizonsync_core;
mod cmdkit;
#[cfg(any())]
mod legacy_glue;

use horizonsync_core as core;
use mod_api::{TriState,
    ArmorStandManipulateEvent, AttackEntityEvent, AttributeModifier, AttributeOperation, Identifier, ItemStack,
    ModifierLifetime, BreakBlockEvent, Command, CommandArgumentValue,
    CommandInvocation, CommandSource, Compound, Config, DataKind, ConfigKind, ContainerClickEvent, ContainerOpenedEvent, EntityInteractEvent,
    EntityPlaceEvent, Flow, GameMode, HostSide, Hooks, InteractionResult, ItemPickedUpEvent, ItemTossEvent,
    GameRuleValue, HostTransaction, ItemPlace, ItemResource, LeftClickBlockEvent, LevelRandomHost,
    LivingDropsEvent, LivingIncomingDamageEvent, LivingRef,
    MenuClickedEvent, MenuClosedEvent, MenuRef, MenuReplace, PlayerDiedEvent, NodeDefault, PermissionGatherNodesEvent, PermissionLevel,
    PermissionNode, PermissionValueType, PlayerAdvancementDoneCancelEvent, PlayerCommandEvent, PlayerLoggedInEvent, PlayerLoggedOutEvent, PlayerRef,
    ModServiceCallEvent, ModServiceError, PlayerSaveToFileEvent,
    RegisterCommandsEvent, RegisterNodeCommandsEvent, RegisterConfigsEvent, RightClickBlockEvent, RightClickItemEvent, RunModCommandEvent,
    ServerAboutToStartEvent, ServerHost, ServerStoppingEvent, ServerTickEvent, ServerTickPhase,
    StatType, Tag, Text, UseItemOnBlockEvent, WorldSavedEvent,
};
use std::sync::Mutex;

const ID: &str = "husksync";
/// Relative to the server folder. Only `enabled = true` on its own line turns the mod on.
const GATE_FILE: &str = "config/husksync-mod.toml";
const GATE_TEXT: &str = "# HorizonSync (husksync mod). Off unless a line below says enabled = true.\n\
# Before enabling: set the database and Redis hosts in config/horizonsync/config.toml.\n\
enabled = false\n";
/// Ticks a player who joins dead may wait for their own Respawn click before the mod respawns
/// them (HuskSync: 200).
const RESPAWN_WAIT_TICKS: u32 = 200;

fn log(line: &str) {
    eprintln!("[husksync] {line}");
}

/// True when the gate file has `enabled = true` on a line of its own (comments ignored).
fn enabled() -> bool {
    std::fs::read_to_string(GATE_FILE).is_ok_and(|text| {
        text.lines().any(|line| line.split('#').next().unwrap_or("").trim() == "enabled = true")
    })
}

/// Core's example config with every host replaced by `disabled.invalid` (RFC 2606: never resolves),
/// so a server that is not set up for the sync reaches neither MariaDB nor Redis.
fn disabled_core_config() -> &'static str {
    Box::leak(core::DEFAULT_CONFIG.replace("host = \"localhost\"", "host = \"disabled.invalid\"").into_boxed_str())
}

/// The command labels this mod registers (`husksync`, `userdata`, ...).
fn labels() -> Vec<String> {
    let mut labels: Vec<String> = core::command_usages()
        .into_iter()
        .filter_map(|(usage, _)| usage.split_whitespace().next().map(str::to_owned))
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

/// A plan for a player who was dead when it came.
struct Deferred {
    player: u128,
    plan: Box<core::ApplyPlan>,
    token: u64,
    waited: u32,
}

/// An open `/inventory` or `/enderchest` menu its viewer may edit: the clicks are carried out here (the
/// menu itself moves nothing) and the contents are saved when it closes.
struct EditMenu {
    viewer: u128,
    window: i32,
    edit: core::MenuEdit,
    rows: u8,
    /// The menu's own slots as the core stores them, as of the last click that changed them.
    items: Vec<Option<core::StoredItem>>,
    /// Whether a click changed anything: a menu only looked at saves nothing.
    changed: bool,
    /// A drag in progress (its start came, its end not yet).
    drag: Option<Drag>,
}

/// A drag in an editable menu: the button it started with and the menu slots it has crossed so far.
#[derive(Clone, Debug, PartialEq)]
struct Drag {
    left: bool,
    slots: Vec<usize>,
}

#[derive(Default)]
struct Mod {
    edit_menus: Mutex<Vec<EditMenu>>,
    deferred: Mutex<Vec<Deferred>>,
    /// Players read at `player_save_to_file` this tick, for the leave snapshot in `player_logged_out`
    /// (the leave's save comes first, with the player still readable). Emptied every tick start, so
    /// an autosave's read never stands in for a leave.
    saved_now: Mutex<Vec<(u128, core::Nbt)>>,
}

// ----- NBT between the game (horizon_core `Tag`) and the core (`Nbt`) -----

/// The game's compound tag as the core's NBT type. Same tags, same values; floats and doubles come
/// from their bit patterns. An end tag (only an empty list's element) becomes an empty list.
impl Mod {
    /// One click of a drag (mode 5, `ClickType::QUICK_CRAFT`): the start (button 0 left, 4 right), each added
    /// slot (1 / 5) and the end (2 / 6). Returns the drag when its end comes and it has crossed slots.
    fn drag_step(&self, viewer: u128, window: i32, button: i32, slot: Option<usize>) -> Option<Drag> {
        let mut menus = self.edit_menus.lock().unwrap_or_else(|e| e.into_inner());
        let menu = menus.iter_mut().find(|m| m.viewer == viewer && m.window == window)?;
        match button {
            0 | 4 => {
                menu.drag = Some(Drag { left: button == 0, slots: Vec::new() });
                None
            }
            1 | 5 => {
                if let (Some(drag), Some(slot)) = (menu.drag.as_mut(), slot) {
                    if drag.left == (button == 1) && !drag.slots.contains(&slot) {
                        drag.slots.push(slot);
                    }
                }
                None
            }
            2 | 6 => {
                let drag = menu.drag.take()?;
                (drag.left == (button == 2) && !drag.slots.is_empty()).then_some(drag)
            }
            _ => None,
        }
    }
}

fn to_core(tag: &Tag) -> core::Nbt {
    match tag {
        Tag::End => core::Nbt::List(Vec::new()),
        Tag::Byte(v) => core::Nbt::Byte(*v),
        Tag::Short(v) => core::Nbt::Short(*v),
        Tag::Int(v) => core::Nbt::Int(*v),
        Tag::Long(v) => core::Nbt::Long(*v),
        Tag::Float(bits) => core::Nbt::Float(f32::from_bits(*bits)),
        Tag::Double(bits) => core::Nbt::Double(f64::from_bits(*bits)),
        Tag::ByteArray(v) => core::Nbt::ByteArray(v.iter().map(|b| *b as i8).collect()),
        Tag::String(s) => core::Nbt::String(s.to_string_lossy()),
        Tag::List(items) => core::Nbt::List(items.iter().map(to_core).collect()),
        Tag::Compound(map) => {
            let mut out = core::Nbt::compound();
            for (key, value) in map {
                out.put(&key.to_string_lossy(), to_core(value));
            }
            out
        }
        Tag::IntArray(v) => core::Nbt::IntArray(v.clone()),
        Tag::LongArray(v) => core::Nbt::LongArray(v.clone()),
    }
}

/// The core's NBT as the game's tag; None for a value the game cannot hold, so the caller refuses
/// the whole write.
fn to_tag(nbt: &core::Nbt) -> Option<Tag> {
    Some(match nbt {
        core::Nbt::Byte(v) => Tag::Byte(*v),
        core::Nbt::Short(v) => Tag::Short(*v),
        core::Nbt::Int(v) => Tag::Int(*v),
        core::Nbt::Long(v) => Tag::Long(*v),
        core::Nbt::Float(v) => Tag::Float(v.to_bits()),
        core::Nbt::Double(v) => Tag::Double(v.to_bits()),
        core::Nbt::ByteArray(v) => Tag::ByteArray(v.iter().map(|b| *b as u8).collect()),
        core::Nbt::String(s) => Tag::String(s.as_str().into()),
        core::Nbt::List(items) => Tag::List(items.iter().map(to_tag).collect::<Option<Vec<_>>>()?),
        core::Nbt::Compound(map) => {
            let mut out = Compound::new();
            for (key, value) in map {
                out.insert(key.as_str().into(), to_tag(value)?);
            }
            Tag::Compound(out)
        }
        core::Nbt::IntArray(v) => Tag::IntArray(v.clone()),
        core::Nbt::LongArray(v) => Tag::LongArray(v.clone()),
    })
}

/// The compound a plan's persistent data is, for `set_persistent_data`; None when it is not one.
fn persistent_compound(nbt: &core::Nbt) -> Option<Compound> {
    match to_tag(nbt)? {
        Tag::Compound(map) => Some(map),
        _ => None,
    }
}

/// The player's data as the core reads it: the game's entity compound, the advancements text and
/// the mods' persistent compound. The last is put where Paper keeps Bukkit's container
/// (`BukkitValues`), which the core's capture reads. None when the player is not on the server.
fn read_player(host: &mut dyn ServerHost, uuid: u128) -> Option<core::Nbt> {
    let player = host.player(uuid)?;
    let entity = player.entity();
    let mut nbt = to_core(&Tag::Compound(entity.nbt(host)?));
    // Advancements: `PlayerAdvancements.save`'s JSON, from `player_advancements`.
    if core::feature_enabled("husksync:advancements") {
        if let Some(json) = player.advancements(&*host) {
            nbt.put(core::records::RECORD_ADVANCEMENTS, core::Nbt::String(json));
        }
    }
    if core::feature_enabled("husksync:statistics") {
        if let Some(json) = read_statistics(&*host, player) {
            nbt.put(core::records::RECORD_STATISTICS, core::Nbt::String(json));
        }
    }
    if let Some(data) = player.persistent_data(&*host) {
        nbt.put("NeoForgeData", to_core(&Tag::Compound(data)));
    }
    // `persist_locked_maps`: locked maps in the inventory and the ender chest keep their pixels in the map tables.
    for list in ["Inventory", "EnderItems"] {
        if let Some(core::Nbt::List(stacks)) = nbt.get_mut(list) {
            for stack in stacks {
                core::persist_maps(stack, &mut HostMaps { host: &mut *host });
            }
        }
    }
    core::player::mod_data_as_bukkit_values(&mut nbt);
    Some(nbt)
}

/// The statistic types HuskSync syncs: vanilla's category name, the type and the registry that lists the keys.
const STAT_CATEGORIES: [(&str, StatType, &str); 9] = [
    ("minecraft:mined", StatType::Mined, "minecraft:block"),
    ("minecraft:crafted", StatType::Crafted, "minecraft:item"),
    ("minecraft:used", StatType::Used, "minecraft:item"),
    ("minecraft:broken", StatType::Broken, "minecraft:item"),
    ("minecraft:picked_up", StatType::PickedUp, "minecraft:item"),
    ("minecraft:dropped", StatType::Dropped, "minecraft:item"),
    ("minecraft:killed", StatType::Killed, "minecraft:entity_type"),
    ("minecraft:killed_by", StatType::KilledBy, "minecraft:entity_type"),
    ("minecraft:custom", StatType::Custom, "minecraft:custom_stat"),
];

/// The player's statistics as vanilla's `stats/<uuid>.json` says them (`{"stats":{"minecraft:mined":
/// {"minecraft:stone":5}}}`, counts above zero only): every key of every registry is asked, as the game
/// has no list of what a player has counted.
fn read_statistics(host: &dyn ServerHost, player: PlayerRef) -> Option<String> {
    let mut found: Vec<(&str, String, i32)> = Vec::new();
    for (category, kind, registry) in STAT_CATEGORIES {
        let Some(keys) = host.registry_entries(registry) else {
            continue;
        };
        for key in keys {
            let id = key.to_string();
            let count = player.stat(&*host, kind, &id).unwrap_or(0);
            if count > 0 {
                found.push((category, id, count));
            }
        }
    }
    Some(statistics_document(&found))
}

/// The `stats/<uuid>.json` text of counted statistics (category, key, count).
fn statistics_document(found: &[(&str, String, i32)]) -> String {
    let mut stats = serde_json::Map::new();
    for (category, key, count) in found {
        let entry = stats.entry((*category).to_owned()).or_insert_with(|| serde_json::json!({}));
        entry[key.as_str()] = serde_json::json!(count);
    }
    serde_json::json!({ "stats": stats }).to_string()
}

/// A plan's statistics (`{"stats":{category:{key:count}}}`) as (type, key, count) to set. A category the
/// game does not have, a key that is not a name and a count that is negative or too big are left out.
fn statistic_updates(plan: &serde_json::Value) -> Vec<(StatType, String, i32)> {
    let mut out = Vec::new();
    let Some(categories) = plan.get("stats").and_then(|s| s.as_object()) else {
        return out;
    };
    for (category, counts) in categories {
        let Some((_, kind, _)) = STAT_CATEGORIES.iter().find(|(name, _, _)| name == category) else {
            continue;
        };
        for (key, count) in counts.as_object().into_iter().flatten() {
            if let Some(count) = count.as_i64().and_then(|c| i32::try_from(c).ok()).filter(|c| *c >= 0) {
                out.push((*kind, key.clone(), count));
            }
        }
    }
    out
}

/// Binary NBT (big-endian, Java's file form) as the core's NBT, one tag of type `id`.
fn nbt_tag(id: u8, b: &[u8], i: &mut usize, depth: u32) -> Option<core::Nbt> {
    fn take<'a>(b: &'a [u8], i: &mut usize, n: usize) -> Option<&'a [u8]> {
        let s = b.get(*i..i.checked_add(n)?)?;
        *i += n;
        Some(s)
    }
    fn int(b: &[u8], i: &mut usize) -> Option<i32> {
        Some(i32::from_be_bytes(take(b, i, 4)?.try_into().ok()?))
    }
    fn string(b: &[u8], i: &mut usize) -> Option<String> {
        let n = u16::from_be_bytes(take(b, i, 2)?.try_into().ok()?) as usize;
        // Java's modified UTF-8: the same as UTF-8 for every text a player file holds but NUL and
        // surrogate pairs, which are kept as replacement characters.
        Some(String::from_utf8_lossy(take(b, i, n)?).into_owned())
    }
    if depth > 512 {
        return None;
    }
    let len = |b: &[u8], i: &mut usize| int(b, i).and_then(|n| usize::try_from(n).ok());
    Some(match id {
        1 => core::Nbt::Byte(take(b, i, 1)?[0] as i8),
        2 => core::Nbt::Short(i16::from_be_bytes(take(b, i, 2)?.try_into().ok()?)),
        3 => core::Nbt::Int(int(b, i)?),
        4 => core::Nbt::Long(i64::from_be_bytes(take(b, i, 8)?.try_into().ok()?)),
        5 => core::Nbt::Float(f32::from_be_bytes(take(b, i, 4)?.try_into().ok()?)),
        6 => core::Nbt::Double(f64::from_be_bytes(take(b, i, 8)?.try_into().ok()?)),
        7 => {
            let n = len(b, i)?;
            core::Nbt::ByteArray(take(b, i, n)?.iter().map(|v| *v as i8).collect())
        }
        8 => core::Nbt::String(string(b, i)?),
        9 => {
            let kind = take(b, i, 1)?[0];
            let n = len(b, i)?;
            let mut items = Vec::new();
            for _ in 0..n {
                items.push(nbt_tag(kind, b, i, depth + 1)?);
            }
            core::Nbt::List(items)
        }
        10 => {
            let mut out = core::Nbt::compound();
            loop {
                let kind = take(b, i, 1)?[0];
                if kind == 0 {
                    break;
                }
                let key = string(b, i)?;
                out.put(&key, nbt_tag(kind, b, i, depth + 1)?);
            }
            out
        }
        11 => {
            let n = len(b, i)?;
            core::Nbt::IntArray((0..n).map(|_| int(b, i)).collect::<Option<_>>()?)
        }
        12 => {
            let n = len(b, i)?;
            core::Nbt::LongArray(
                (0..n)
                    .map(|_| Some(i64::from_be_bytes(take(b, i, 8)?.try_into().ok()?)))
                    .collect::<Option<_>>()?,
            )
        }
        _ => return None,
    })
}

/// The player as their leave save wrote them, for the leave snapshot when the game no longer lets
/// the player be read: `<directory>/<uuid>.dat` (gzip NBT), and beside `directory` the
/// `stats/<uuid>.json` and `advancements/<uuid>.json` the same save writes. The same compound
/// `read_player` builds. None when the player file is missing or unreadable.
fn read_saved(directory: &std::path::Path, uuid: u128) -> Option<core::Nbt> {
    use std::io::Read;
    let id = core::util::uuid_string(uuid);
    let file = std::fs::File::open(directory.join(format!("{id}.dat"))).ok()?;
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(file).take(64 << 20).read_to_end(&mut bytes).ok()?;
    // The root: type 10, a name (empty), then the compound.
    let mut i = 1usize;
    if bytes.first() != Some(&10) {
        return None;
    }
    let name = u16::from_be_bytes(bytes.get(1..3)?.try_into().ok()?) as usize;
    i += 2 + name;
    let mut nbt = nbt_tag(10, &bytes, &mut i, 0)?;
    let parent = directory.parent()?;
    if let Ok(json) = std::fs::read_to_string(parent.join("advancements").join(format!("{id}.json"))) {
        nbt.put(core::records::RECORD_ADVANCEMENTS, core::Nbt::String(json));
    }
    if let Ok(json) = std::fs::read_to_string(parent.join("stats").join(format!("{id}.json"))) {
        nbt.put(core::records::RECORD_STATISTICS, core::Nbt::String(json));
    }
    core::player::mod_data_as_bukkit_values(&mut nbt);
    Some(nbt)
}

/// Every player on the server, read as `read_player` reads one (for stop and world save).
fn all_players(host: &mut dyn ServerHost) -> Vec<(u128, core::Nbt)> {
    let uuids: Vec<u128> = players_online(&*host).into_iter().map(|(uuid, _)| uuid).collect();
    uuids.into_iter().filter_map(|uuid| read_player(host, uuid).map(|nbt| (uuid, nbt))).collect()
}

/// Items of a plan as the game's stacks, slot by slot (`item_from_snbt`). Err names why the plan
/// cannot be applied: an item the game does not read, or an item saved by a newer game (an older one is upgraded).
/// The game side of the locked-map persistence: maps are looked up and made in the overworld
/// (`Bukkit.getWorlds().get(0)`, `getDefaultMapWorld`).
struct HostMaps<'a> {
    host: &'a mut dyn ServerHost,
}

impl core::maps::MapWorld for HostMaps<'_> {
    fn local(&mut self, id: i32) -> Option<core::maps::LocalMap> {
        let level = self.host.level("minecraft:overworld")?;
        let state = level.map_data(&*self.host, id)?;
        Some(core::maps::LocalMap {
            locked: state.locked,
            pixels: core::maps::MapPixels {
                colors: state.colors,
                dimension: state.dimension,
                scale: state.scale as i8,
                x_center: state.center[0],
                z_center: state.center[1],
            },
        })
    }

    fn create(&mut self, p: &core::maps::MapPixels) -> Option<i32> {
        let level = self.host.level("minecraft:overworld")?;
        let id = level.new_map(self.host, [p.x_center, p.z_center], 0, &p.colors)?;
        let _ = level.set_map_locked(self.host, id, true);
        Some(id)
    }
}

/// An item saved at an older data version as the game's datafixers bring it to `version`.
fn upgraded_item(host: &dyn ServerHost, stored: &core::StoredItem, version: i32) -> Result<core::Nbt, String> {
    let Some(Tag::Compound(item)) = to_tag(&stored.item) else { return Err("not a compound".into()) };
    mod_api::prelude::WorldEditServerHost::data_fix(host, DataKind::ItemStack, item, stored.data_version, version)
        .map(|item| to_core(&Tag::Compound(item)))
        .map_err(|e| e.to_string())
}

fn stacks(host: &dyn ServerHost, slots: &[Option<core::StoredItem>]) -> Result<Vec<Option<ItemStack>>, String> {
    let version = host.server_data_version();
    slots
        .iter()
        .enumerate()
        .map(|(slot, stored)| {
            let Some(stored) = stored else { return Ok(None) };
            let snbt = match stored.data_version.cmp(&version) {
                std::cmp::Ordering::Equal => stored.item.to_snbt(),
                // Saved by an older game (a 26.3 snapshot on 26.4.1): the game's own item datafixers upgrade it.
                std::cmp::Ordering::Less => upgraded_item(host, stored, version)
                    .map_err(|e| format!("slot {slot}: item of data version {}: {e}", stored.data_version))?
                    .to_snbt(),
                std::cmp::Ordering::Greater => {
                    return Err(format!(
                        "slot {slot}: item data version {} is newer than the server's {version}",
                        stored.data_version
                    ));
                }
            };
            host.item_from_snbt(&snbt).map(Some).ok_or_else(|| format!("slot {slot}: item not readable: {snbt}"))
        })
        .collect()
}

/// The vanilla `attributes` list of a plan as (id, base, modifiers), for `living_set_attribute_base`
/// and `living_replace_attribute_modifier`. Err for an entry or modifier that cannot be read.
fn attribute_list(list: &core::Nbt) -> Result<Vec<(String, f64, Vec<AttributeModifier>)>, String> {
    let Some(entries) = list.as_list() else {
        return Err("attributes are not a list".into());
    };
    entries
        .iter()
        .map(|e| {
            let id = e.str_at("id").ok_or("attribute without id")?.to_owned();
            let base = e.f64_at("base").ok_or_else(|| format!("{id}: no base"))?;
            let mut mods = Vec::new();
            for m in e.get("modifiers").and_then(core::Nbt::as_list).unwrap_or(&[]) {
                let mid = m.str_at("id").and_then(|i| Identifier::parse(i).ok());
                let amount = m.f64_at("amount");
                let op = match m.str_at("operation") {
                    Some("add_value") => Some(AttributeOperation::AddValue),
                    Some("add_multiplied_base") => Some(AttributeOperation::AddMultipliedBase),
                    Some("add_multiplied_total") => Some(AttributeOperation::AddMultipliedTotal),
                    _ => None,
                };
                let (Some(mid), Some(amount), Some(op)) = (mid, amount, op) else {
                    return Err(format!("{id}: unreadable modifier {}", m.to_snbt()));
                };
                mods.push(AttributeModifier::new(mid, amount, op));
            }
            Ok((id, base, mods))
        })
        .collect()
}

fn finite_or(v: f32, or: f32) -> f32 {
    if v.is_finite() { v } else { or }
}

/// Whether the player is in the world but dead (`LivingEntity.isAlive` is false) and the health data
/// type is on: HuskSync only waits for the respawn then (`user.isDead() && Identifier.HEALTH.isEnabled()`).
fn is_dead(host: &dyn ServerHost, uuid: u128) -> bool {
    core::feature_enabled("husksync:health")
        && host
            .player(uuid)
            .is_some_and(|p| LivingRef::new(p.entity()).alive(host) == Some(false))
}

/// Respawns a dead player as their own Respawn click would (`player_respawn`). False when the
/// player is alive, gone, or the engine refuses.
fn respawn(host: &mut dyn ServerHost, uuid: u128) -> bool {
    let Some(player) = host.player(uuid) else {
        return false;
    };
    player.respawn(host).is_ok()
}

/// A typed Boolean permission node, as the game's handler answers it.
fn boolean_node(name: &str) -> PermissionNode {
    PermissionNode::new(name, PermissionValueType::Boolean)
}

/// Every node `core::permission_for` can name, with its default operator level: the group nodes (the
/// command, the inventory and ender chest views), the sub-command nodes and the edit nodes. The bare
/// `/husksync` and `about` are for everyone (HuskSync's `Permission.Default.TRUE`).
fn permission_nodes() -> Vec<(String, u8)> {
    let op = core::commands::OP;
    let mut nodes: Vec<(String, u8)> = vec![("husksync.command.husksync".into(), 0)];
    for sub in ["status", "reload", "update", "dump"] {
        nodes.push((format!("husksync.command.husksync.{sub}"), op));
    }
    nodes.push(("husksync.command.userdata".into(), op));
    for sub in ["view", "list", "delete", "save", "restore", "pin", "dump"] {
        nodes.push((format!("husksync.command.userdata.{sub}"), op));
    }
    for group in ["inventory", "enderchest"] {
        nodes.push((format!("husksync.command.{group}"), op));
        // HuskSync never declares the edit nodes: Bukkit's default for an unknown node is operators.
        nodes.push((format!("husksync.command.{group}.edit"), op));
    }
    nodes
}

/// The menu's own slots (the first `rows * 9`) as the core stores them.
fn menu_items(host: &mut dyn ServerHost, menu: MenuRef, rows: u8) -> Vec<Option<core::StoredItem>> {
    let version = host.server_data_version();
    let mut out = Vec::new();
    for slot in 0..usize::from(rows) * 9 {
        let stack = ItemPlace::MenuSlot { menu, slot }.stack(host);
        out.push(stack.and_then(|stack| {
            let compound = stack.to_nbt(&*host)?;
            Some(core::StoredItem { item: to_core(&Tag::Compound(compound)), data_version: version })
        }));
    }
    out
}

/// The clicks this mod carries out in an editable menu (`ClickType` ids 0, 1, 2 and 6 with their buttons):
/// a left or right pick up / put down / swap, a shift-click, a number key or off hand swap (button 40), and
/// a double click. Drags (5) are carried out from their end and throws (4, and a click outside the window)
/// by `throw_click`; the middle button (3) is not carried out.
fn carried_click(mode: i32, button: i32) -> bool {
    match mode {
        0 | 1 => matches!(button, 0 | 1),
        2 => matches!(button, 0..=8 | 40),
        6 => button == 0,
        _ => false,
    }
}

/// What a left (`true`) or right drag leaves in each of its `slots` from a cursor of `carried`: the cursor's
/// stack shared out evenly, or one each. Zero when there is nothing to share.
fn drag_share(carried: u32, slots: usize, left: bool) -> u32 {
    if slots == 0 {
        return 0;
    }
    if left { carried / u32::try_from(slots).unwrap_or(u32::MAX) } else { 1 }
}

/// Swaps two places' stacks, each as far as the other takes it. Both are taken out before either is put
/// back, so a swap that cannot be carried out whole changes nothing.
fn swap_places(host: &mut dyn ServerHost, tx: &mod_api::Transaction, a: &ItemPlace, b: &ItemPlace) -> Result<(), ()> {
    let stack_a = a.stack(host).map(|s| (ItemResource::of(&s), s.count()));
    let stack_b = b.stack(host).map(|s| (ItemResource::of(&s), s.count()));
    if stack_a.is_none() && stack_b.is_none() {
        return Err(());
    }
    let mut ok = true;
    if let Some((resource, count)) = &stack_a {
        ok &= a.extract(host, tx, resource, *count) == *count;
    }
    if let Some((resource, count)) = &stack_b {
        ok &= b.extract(host, tx, resource, *count) == *count;
    }
    if let Some((resource, count)) = &stack_a {
        ok &= b.insert(host, tx, resource, *count) == *count;
    }
    if let Some((resource, count)) = &stack_b {
        ok &= a.insert(host, tx, resource, *count) == *count;
    }
    if ok { Ok(()) } else { Err(()) }
}

/// Throws in an editable menu (`ClickType.DROP` / `CONTROL_DROP`, and a click outside the window): the key
/// drops one item of the slot (`button` 0) or the whole stack (1); a click outside drops the cursor's stack
/// (button 0) or one item of it (1). The items leave the menu and are thrown by the viewer
/// (`Player.drop(stack, false, true)`), and a refused toss gives them back. True when something moved.
fn throw_click(host: &mut dyn ServerHost, menu: MenuRef, viewer: u128, slot: Option<usize>, button: i32, mode: i32) -> bool {
    let (place, all) = match (mode, slot) {
        (4, Some(slot)) => (ItemPlace::MenuSlot { menu, slot }, button == 1),
        (0, None) if matches!(button, 0 | 1) => (menu.cursor(), button == 0),
        _ => return false,
    };
    let Some(stack) = place.stack(host) else { return false };
    let count = if all { stack.count() } else { 1 };
    let resource = ItemResource::of(&stack);
    let taken: Result<(), ()> = host.transaction(|host, tx| {
        if place.extract(host, tx, &resource, count) == count { Ok(()) } else { Err(()) }
    });
    if taken.is_err() {
        return false;
    }
    let mut thrown = stack;
    if thrown.set_count(count).is_err() {
        return false;
    }
    let Some(player) = host.player(viewer) else { return true };
    match player.drop_stack(host, thrown, true) {
        Ok(None) => {}
        // A refused toss: the stack goes back where it came from.
        Ok(Some(back)) => {
            let _ = host.transaction(|host, tx| {
                place.insert(host, tx, &ItemResource::of(&back), back.count());
                Ok::<(), ()>(())
            });
        }
        Err(_) => {}
    }
    true
}

/// `BukkitEventListener.handlePlayerQuit`: the stack on a leaving player's cursor is dropped where they stand
/// (unless their data is still locked), so it is not lost with the menu.
fn drop_cursor(host: &mut dyn ServerHost, uuid: u128) {
    if core::is_locked(uuid) {
        return;
    }
    let Some(player) = host.player(uuid) else { return };
    let Some(menu) = player.container_menu(&*host) else { return };
    let cursor = menu.cursor();
    let Some(stack) = cursor.stack(host) else { return };
    let resource = ItemResource::of(&stack);
    let count = stack.count();
    let taken: Result<(), ()> = host.transaction(|host, tx| {
        if cursor.extract(host, tx, &resource, count) == count { Ok(()) } else { Err(()) }
    });
    if taken.is_ok() {
        let _ = player.drop_stack(host, stack, false);
    }
}

/// A click in an editable menu, as vanilla's `doClick` does it for the kinds that move items: a left or right
/// click that picks a stack up, puts the cursor's down or swaps them (a right click takes half or puts one),
/// a shift-click that sends a stack from the menu's own slots (the first `own`) to the viewer's inventory part
/// and the other way, a number key (hotbar `button` 0..=8) or off hand (40) swap with the viewer's own
/// inventory, and a double click that gathers the cursor's kind from every slot. Everything in one
/// transaction, so a click that cannot be carried out whole changes nothing. True when something moved.
fn edit_click(host: &mut dyn ServerHost, menu: MenuRef, viewer: u128, own: usize, slot: usize, button: i32, mode: i32) -> bool {
    if !carried_click(mode, button) {
        return false;
    }
    let place = ItemPlace::MenuSlot { menu, slot };
    let cursor = menu.cursor();
    let moved: Result<(), ()> = host.transaction(|host, tx| {
        if mode == 2 {
            // The viewer's hotbar is the last nine of their inventory part (`own + 27..own + 36`), the off hand
            // is the player's own slot -106.
            let other = if button == 40 {
                ItemPlace::PlayerSlot { player: viewer, slot: -106 }
            } else {
                let hotbar = own + 27 + usize::try_from(button).unwrap_or(0);
                if hotbar == slot {
                    return Err(());
                }
                ItemPlace::MenuSlot { menu, slot: hotbar }
            };
            return swap_places(host, tx, &place, &other);
        }
        if mode == 6 {
            // Every slot of the menu gives its stacks of the cursor's kind until the cursor is as full as it takes.
            let Some(carried) = cursor.stack(host) else { return Err(()) };
            let resource = ItemResource::of(&carried);
            let mut gathered = 0;
            for source in 0..own + 36 {
                let from = ItemPlace::MenuSlot { menu, slot: source };
                let Some(stack) = from.stack(host) else { continue };
                if !(stack.same_item(&carried) && stack.same_components(&carried)) {
                    continue;
                }
                let placed = cursor.insert(host, tx, &resource, stack.count());
                if placed > 0 {
                    if from.extract(host, tx, &resource, placed) != placed {
                        return Err(());
                    }
                    gathered += placed;
                }
            }
            return if gathered > 0 { Ok(()) } else { Err(()) };
        }
        let here = place.stack(host);
        if mode == 1 {
            let Some(stack) = here else { return Err(()) };
            let resource = ItemResource::of(&stack);
            let targets = if slot < own { own..own + 36 } else { 0..own };
            let mut left = stack.count();
            for target in targets {
                if left == 0 {
                    break;
                }
                left -= ItemPlace::MenuSlot { menu, slot: target }.insert(host, tx, &resource, left).min(left);
            }
            let sent = stack.count() - left;
            return if sent > 0 && place.extract(host, tx, &resource, sent) == sent { Ok(()) } else { Err(()) };
        }
        let held = cursor.stack(host);
        match (held, here) {
            (None, None) => Err(()),
            // Pick up: all of the slot's stack, or half of it (rounded up) on a right click.
            (None, Some(stack)) => {
                let take = if button == 1 { stack.count().div_ceil(2) } else { stack.count() };
                let resource = ItemResource::of(&stack);
                let ok = place.extract(host, tx, &resource, take) == take && cursor.insert(host, tx, &resource, take) == take;
                if ok { Ok(()) } else { Err(()) }
            }
            // Put down onto an empty slot or the same stack: all of the cursor's, or one on a right click.
            (Some(carried), None) => put_down(host, tx, &place, &cursor, &carried, button),
            (Some(carried), Some(stack)) if carried.same_item(&stack) && carried.same_components(&stack) => {
                put_down(host, tx, &place, &cursor, &carried, button)
            }
            // Another stack: swap.
            (Some(carried), Some(stack)) => {
                let (carried_resource, resource) = (ItemResource::of(&carried), ItemResource::of(&stack));
                let (carried_count, count) = (carried.count(), stack.count());
                let ok = place.extract(host, tx, &resource, count) == count
                    && cursor.extract(host, tx, &carried_resource, carried_count) == carried_count
                    && place.insert(host, tx, &carried_resource, carried_count) == carried_count
                    && cursor.insert(host, tx, &resource, count) == count;
                if ok { Ok(()) } else { Err(()) }
            }
        }
    });
    moved.is_ok()
}

/// Moves the cursor's stack (or one of it on a right click) into the slot as far as the slot takes it.
fn put_down(
    host: &mut dyn ServerHost,
    tx: &mod_api::Transaction,
    place: &ItemPlace,
    cursor: &ItemPlace,
    carried: &ItemStack,
    button: i32,
) -> Result<(), ()> {
    let resource = ItemResource::of(carried);
    let put = if button == 1 { 1 } else { carried.count() };
    let placed = place.insert(host, tx, &resource, put);
    if placed > 0 && cursor.extract(host, tx, &resource, placed) == placed { Ok(()) } else { Err(()) }
}

/// The end of a drag: the cursor's stack is shared out over the dragged slots (`drag_share`), each slot taking
/// what it accepts (empty or the cursor's kind), and the rest stays on the cursor. True when something moved.
fn drag_carry(host: &mut dyn ServerHost, menu: MenuRef, drag: &Drag) -> bool {
    let cursor = menu.cursor();
    let moved: Result<(), ()> = host.transaction(|host, tx| {
        let Some(carried) = cursor.stack(host) else { return Err(()) };
        let resource = ItemResource::of(&carried);
        let share = drag_share(carried.count(), drag.slots.len(), drag.left);
        if share == 0 {
            return Err(());
        }
        let mut shared = 0;
        for &slot in &drag.slots {
            let placed = ItemPlace::MenuSlot { menu, slot }.insert(host, tx, &resource, share);
            if placed > 0 {
                if cursor.extract(host, tx, &resource, placed) != placed {
                    return Err(());
                }
                shared += placed;
            }
        }
        if shared > 0 { Ok(()) } else { Err(()) }
    });
    moved.is_ok()
}

/// Item stacks as the core stores them: the vanilla item compound at the server's data version. A stack
/// the game cannot write as a compound is left out.
fn stored_items<'a>(host: &dyn ServerHost, stacks: impl Iterator<Item = &'a ItemStack>) -> Vec<core::StoredItem> {
    let version = host.server_data_version();
    stacks
        .filter_map(|stack| {
            let compound = stack.to_nbt(host)?;
            Some(core::StoredItem { item: to_core(&Tag::Compound(compound)), data_version: version })
        })
        .collect()
}

/// The player inventory's storage slots (hotbar and main); the armour, the off hand and the rest follow.
const INVENTORY_STORAGE: usize = 36;

/// A stack as [`write_slots`] handles it.
trait Pile: std::fmt::Debug + Sized {
    fn pieces(&self) -> u32;
    fn with_pieces(&self, count: u32) -> Option<Self>;
}

impl Pile for ItemStack {
    fn pieces(&self) -> u32 {
        self.count()
    }
    fn with_pieces(&self, count: u32) -> Option<Self> {
        let mut stack = self.clone();
        stack.set_count(count).is_ok().then_some(stack)
    }
}

/// Writes `stacks` slot by slot. The game refuses a stack larger than its item allows now (two stone swords in one slot
/// from an old snapshot): the slot gets as many as it takes, and the others go into free slots below `storage`, so that
/// nothing of the snapshot is lost with the next save. What finds no room is logged.
fn write_slots<S: Pile>(
    what: &str,
    stacks: Vec<Option<S>>,
    storage: usize,
    mut write: impl FnMut(usize, Option<S>) -> bool,
) {
    let mut free: Vec<usize> =
        stacks.iter().enumerate().filter(|(slot, s)| *slot < storage && s.is_none()).map(|(slot, _)| slot).rev().collect();
    let mut rest: Vec<S> = Vec::new();
    for (slot, stack) in stacks.into_iter().enumerate() {
        let Some(stack) = stack else {
            write(slot, None);
            continue;
        };
        if let Some(left) = write_as_many(slot, stack, &mut write) {
            rest.push(left);
        }
    }
    while let Some(stack) = rest.pop() {
        let Some(slot) = free.pop() else {
            log(&format!("{what}: no free slot for {stack:?}, not written"));
            continue;
        };
        let all = stack.pieces();
        if let Some(left) = write_as_many(slot, stack, &mut write) {
            if left.pieces() == all {
                log(&format!("{what}: {left:?} not written, the game refuses it"));
            } else {
                rest.push(left);
            }
        }
    }
}

/// Puts as many of `stack` into `slot` as the game takes there; what is left over, if anything.
fn write_as_many<S: Pile>(slot: usize, stack: S, write: &mut impl FnMut(usize, Option<S>) -> bool) -> Option<S> {
    let all = stack.pieces();
    for count in (1..=all).rev() {
        if !stack.with_pieces(count).is_some_and(|part| write(slot, Some(part))) {
            continue;
        }
        return if count == all { None } else { stack.with_pieces(all - count) };
    }
    Some(stack)
}

/// Carries out an apply plan on a player who is on, in HuskSync's dependency order. False when the
/// plan cannot be applied or the player is not here. Everything that can be refused is checked
/// before the first write (items readable at the server's data version, attributes readable); the
/// persistent data and the advancements are written first, and if the engine refuses one, nothing
/// else of the plan is written.
fn apply(host: &mut dyn ServerHost, uuid: u128, plan: &core::ApplyPlan) -> bool {
    let refuse = |why: String| {
        log(&format!("snapshot not applied for {uuid:032x}: {why}"));
        false
    };
    let rebuilt = |host: &mut dyn ServerHost, slots: &[Option<core::StoredItem>]| {
        let mut slots = slots.to_vec();
        for stored in slots.iter_mut().flatten() {
            core::apply_maps(&mut stored.item, &mut HostMaps { host: &mut *host });
        }
        slots
    };
    let inventory = match &plan.inventory {
        Some((slots, held)) => match { let slots = rebuilt(&mut *host, slots); stacks(&*host, &slots) } {
            Ok(stacks) => Some((stacks, *held)),
            Err(why) => return refuse(format!("inventory {why}")),
        },
        None => None,
    };
    let ender_chest = match &plan.ender_chest {
        Some(slots) => match { let slots = rebuilt(&mut *host, slots); stacks(&*host, &slots) } {
            Ok(stacks) => Some(stacks),
            Err(why) => return refuse(format!("ender chest {why}")),
        },
        None => None,
    };
    let attributes = match &plan.attributes {
        Some(list) => match attribute_list(list) {
            Ok(list) => Some(list),
            Err(why) => return refuse(format!("attributes: {why}")),
        },
        None => None,
    };
    let Some(player) = host.player(uuid) else {
        return false;
    };
    if let Some(data) = &plan.persistent_data {
        let Some(compound) = persistent_compound(data) else {
            log(&format!("persistent data not applied for {uuid:032x}: not a compound"));
            return false;
        };
        if player.set_persistent_data(host, compound).is_err() {
            log(&format!("persistent data not applied for {uuid:032x}: refused by the engine"));
            return false;
        }
    }
    // Advancements: `player_set_advancements` loads the saved progress as vanilla loads its file (nothing is awarded: no
    // toast, chat line or reward).
    if let Some(advancements) = &plan.advancements {
        if !player.set_advancements(host, &advancements.to_string()) {
            log(&format!("advancements not applied for {uuid:032x}"));
        }
    }
    // Statistics: each saved count replaces the player's (`Player.resetStat`, then `awardStat`); a statistic the
    // snapshot does not list keeps its count, as Bukkit's `setStatistic` loop does.
    if let Some(stats) = &plan.statistics {
        for (kind, key, count) in statistic_updates(stats) {
            if !player.reset_stat(host, kind, &key) {
                log(&format!("statistic {key} not written for {uuid:032x}"));
                continue;
            }
            if count > 0 && !player.award_stat(host, kind, &key, count) {
                log(&format!("statistic {key} not awarded for {uuid:032x}"));
            }
        }
    }
    // Inventory (all 43 vanilla slots, empty ones cleared) and the held slot, then the ender chest.
    if let Some((stacks, held)) = inventory {
        write_slots(&format!("inventory of {uuid:032x}"), stacks, INVENTORY_STORAGE, |slot, stack| {
            player.set_inventory_slot(host, slot as u32, stack).is_ok()
        });
        player.set_selected_slot(host, held.clamp(0, 8) as usize);
    }
    if let Some(stacks) = ender_chest {
        write_slots(&format!("ender chest of {uuid:032x}"), stacks, usize::MAX, |slot, stack| {
            player.set_ender_chest_slot(host, slot as u32, stack).is_ok()
        });
    }
    let living = LivingRef::new(player.entity());
    if let Some(effects) = &plan.effects {
        // Replace all effects, as HuskSync's `setActivePotionEffects` does.
        living.remove_all_effects(host);
        for e in effects {
            // TODO(verify): the registry accessor for effect keys; `effect_key` is in arismoko's keys host.
            let Some(id) = mod_api::__private::effect_key(&e.kind) else {
                log(&format!("unknown effect {} not applied", e.kind));
                continue;
            };
            let effect = mod_api::ActiveEffect::new(
                id,
                e.duration,
                e.amplifier.clamp(0, 255),
                e.is_ambient,
                e.show_particles,
                // Horizon has no switch for the icon; HuskSync's default is shown.
                true,
            );
            living.add_effect(host, &effect);
        }
    }
    // Attributes as vanilla's AttributeMap.load reads the list: the base, then each saved modifier
    // (permanent, replacing one with the same id). Before health: max_health caps it.
    if let Some(attributes) = attributes {
        for (id, base, modifiers) in attributes {
            if !living.set_attribute_base(host, &id, base) {
                log(&format!("attribute {id} not applied for {uuid:032x}"));
                continue;
            }
            for m in modifiers {
                living.replace_attribute_modifier(host, &id, m, ModifierLifetime::Permanent);
            }
        }
    }
    if let Some(mode) = plan.game_mode {
        let mode = match mode.clamp(0, 3) {
            0 => GameMode::Survival,
            1 => GameMode::Creative,
            2 => GameMode::Adventure,
            _ => GameMode::Spectator,
        };
        player.set_game_mode(host, mode);
    }
    // Flight after the game mode: FlightStatus depends on it.
    if let Some(f) = &plan.flight {
        if let Some(mut abilities) = player.abilities(&*host) {
            abilities.may_fly = f.allow_flight;
            abilities.flying = f.allow_flight && f.is_flying;
            player.set_abilities(host, abilities);
        }
    }
    // Food and experience before health (a max-health cap may lower it).
    if let Some(f) = &plan.hunger {
        player.set_food_level(host, f.food_level.clamp(0, 20));
        player.set_saturation(host, finite_or(f.saturation, 0.0));
        player.set_exhaustion(host, finite_or(f.exhaustion, 0.0));
    }
    if let Some(x) = &plan.experience {
        // arismoko sets the level and the progress as points of the level's bar (not the total):
        // progress * the points this level needs. The total follows from the level.
        player.set_experience_levels(host, x.exp_level.max(0));
        let needed = player.xp_needed_for_next_level(&*host).unwrap_or(0).max(0) as f32;
        let points = (finite_or(x.exp_progress, 0.0).clamp(0.0, 1.0) * needed).floor() as i32;
        player.set_experience_points(host, points);
    }
    if let Some(h) = &plan.health {
        // A dead snapshot (health 0) is not applied: it would kill the player again on every join.
        if (h.health as f32).is_finite() && h.health > 0.0 {
            living.set_health(host, (h.health as f32).min(1024.0));
        }
    }
    if let Some((dim, l)) = &plan.location {
        player.entity().teleport_to_level(host, dim.as_str(), [l.x, l.y, l.z], Some([l.yaw, l.pitch]));
    }
    true
}

/// Shows a line to a player: the action bar or chat.
fn show(host: &mut dyn ServerHost, uuid: u128, line: Text, overlay: bool) {
    let Some(player) = host.player(uuid) else {
        return;
    };
    if overlay {
        let _ = player.action_bar(host, line);
    } else {
        let _ = player.tell(host, line);
    }
}

/// The command line as the player typed it, rebuilt from the parsed invocation: the literal path,
/// then the arguments in parse order. arismoko has no raw-line accessor (TODO(arismoko-api:
/// command_raw_line)); this matches what the core's parser needs for the usages it registers.
fn command_line(_host: &dyn ServerHost, command: &CommandInvocation) -> String {
    // The words and arguments in the usage's order (`userdata dump <user> <version> web` has a word after its arguments).
    let usages: Vec<String> = core::command_usages().into_iter().map(|(usage, _)| usage).collect();
    cmdkit::rebuild(&usages, command)
}

/// The items whose use launches a projectile: bow, crossbow, trident, the throwables, the potions and the bottle, the wind
/// charge, the fishing rod's bobber and the firework rocket.
const LAUNCHING_ITEMS: [&str; 12] = [
    "minecraft:bow",
    "minecraft:crossbow",
    "minecraft:trident",
    "minecraft:snowball",
    "minecraft:egg",
    "minecraft:ender_pearl",
    "minecraft:splash_potion",
    "minecraft:lingering_potion",
    "minecraft:experience_bottle",
    "minecraft:wind_charge",
    "minecraft:fishing_rod",
    "minecraft:firework_rocket",
];

/// Holds a command or action of a player whose data is still loading (BukkitLockedEventListener).
fn acting_flow(host: &dyn ServerHost) -> Flow {
    let locked = host.players().acting_player().is_some_and(|p| core::is_locked(p.uuid()));
    if locked { Flow::Cancel } else { Flow::Continue }
}

/// The online players that are not fake, read from the engine's players table (`Players::players_snapshot`, copied once
/// a tick for every mod): a row's `fake` flag is what `PlayerRef::is_fake` answers (inside a player's turn the table's
/// fallback for an unanswered read is `false`, which the old `!= Some(true)` test also kept). This mod is not in
/// `bots-visible-to`, so its slot of the table lists no bot: the saving is one host call per real player, no more.
fn players_online(host: &dyn ServerHost) -> Vec<(u128, i32)> {
    host.players()
        .players_snapshot()
        .iter()
        .filter(|row| !row.fake)
        .map(|row| (row.uuid(), row.entity_id() as i32))
        .collect()
}

#[mod_api::horizon_mod]
impl Hooks for Mod {
    fn register_configs(&self, _: HostSide, event: &mut RegisterConfigsEvent<'_>) {
        // The gate: off unless enabled, written with the default on the first start.
        let mut gate = Config::new(ID, ConfigKind::Common, GATE_TEXT);
        // arismoko refuses a config path with a folder in it, so the gate is `config/husksync-mod.toml`.
        gate.file = "husksync-mod.toml".to_string();
        event.configs.push(gate);
        // The core's own `config/horizonsync/config.toml` is written by this mod at start when missing
        // (with every host set to disabled.invalid), never by the core's defaults (localhost).
    }

    fn server_about_to_start(&self, _: &mut dyn ServerHost, event: &mut ServerAboutToStartEvent) {
        if !event.dedicated {
            return;
        }
        if !enabled() {
            log("off: config/husksync-mod.toml does not say enabled = true");
            return;
        }
        let Ok(cwd) = std::env::current_dir() else {
            log("no working folder; not started");
            return;
        };
        let config_dir = cwd.join("config");
        let core_file = config_dir.join("horizonsync").join("config.toml");
        if !core_file.exists() {
            let written = std::fs::create_dir_all(config_dir.join("horizonsync"))
                .and_then(|()| std::fs::write(&core_file, disabled_core_config()));
            if let Err(e) = written {
                log(&format!("cannot write {}: {e}; not started", core_file.display()));
                return;
            }
        }
        let folder = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "server".into());
        core::start(&config_dir, &folder);
    }

    // The leave snapshot (HuskSync's DISCONNECT): `player_logged_out` comes after the player left the
    // list, but the game saves a leaving player first (`player_save_to_file`): the player is read there,
    // from the file that save wrote (the game no longer lets a leaving player be read). Only a read of
    // the same tick counts (see `saved_now`).
    fn player_save_to_file(&self, host: &mut dyn ServerHost, event: &mut PlayerSaveToFileEvent<'_>) {
        if !core::running() {
            return;
        }
        drop_cursor(host, event.player);
        // A leaving player is saved after the game stopped letting them be read: then the file the
        // save just wrote is read instead.
        let read = read_player(host, event.player).or_else(|| read_saved(event.directory, event.player));
        if let Some(nbt) = read {
            let mut saved = self.saved_now.lock().unwrap_or_else(|e| e.into_inner());
            saved.retain(|(uuid, _)| *uuid != event.player);
            saved.push((event.player, nbt));
        }
    }

    fn register(&self, registrar: &mut dyn mod_api::Registrar, _: &mod_api::RegistrationContext) {
        cmdkit::register(registrar);
    }

    fn player_logged_out(&self, _: &mut dyn ServerHost, event: &mut PlayerLoggedOutEvent<'_>) {
        cmdkit::left(&event.name);
        if !core::running() {
            return;
        }
        let mut saved = self.saved_now.lock().unwrap_or_else(|e| e.into_inner());
        match saved.iter().position(|(uuid, _)| *uuid == event.player) {
            Some(i) => {
                let (uuid, nbt) = saved.remove(i);
                drop(saved);
                core::on_leave(uuid, &nbt);
            }
            None => log(&format!("no leave snapshot for {}: the player was not read at their last save", event.name)),
        }
    }

    fn server_stopping(&self, host: &mut dyn ServerHost, _: &mut ServerStoppingEvent) {
        // The stop is told with the players still listed (player_logged_out hook doc), so their data
        // is read now and saved with SERVER_SHUTDOWN.
        if core::running() {
            core::on_server_stopping(all_players(host));
        }
    }

    fn world_saved(&self, host: &mut dyn ServerHost, _: &mut WorldSavedEvent) {
        if core::running() {
            core::on_world_save(all_players(host));
        }
    }

    fn player_logged_in(&self, _: &mut dyn ServerHost, event: &mut PlayerLoggedInEvent<'_>) {
        // Fields `player` and `name` follow the hook's documented arguments; not compiled yet.
        core::on_join(event.player, &event.name);
        cmdkit::joined(&event.name);
    }

    /// The service `husksync:api` (`horizonsync_core::api`).
    fn mod_service_call(&self, _: &mut dyn ServerHost, event: &mut ModServiceCallEvent<'_>) -> Option<mod_api::PayloadBytes> {
        if event.service != "husksync:api" {
            return None;
        }
        let text = std::str::from_utf8(&event.payload.0).ok()?;
        core::service(text).map(|reply| mod_api::PayloadBytes(reply.into_bytes()))
    }

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        if !matches!(event.phase, ServerTickPhase::ServerTickStart { world_running: true, .. }) {
            return;
        }
        if !core::running() {
            return;
        }
        self.saved_now.lock().unwrap_or_else(|e| e.into_inner()).clear();
        // Events for the mods that subscribed to `husksync:api`; one that is gone is dropped.
        let (subscribers, lines) = core::api::take_events();
        for id in subscribers {
            let service = format!("{id}:husksync_event");
            for line in &lines {
                if let Err(ModServiceError::ProviderNotLoaded) = host.commands().call_mod_service(&service, line.as_bytes()) {
                    core::api::unsubscribe(&id);
                    break;
                }
            }
        }
        let players = players_online(&*host);
        let deferred = std::mem::take(&mut *self.deferred.lock().unwrap_or_else(|e| e.into_inner()));
        for mut d in deferred {
            if is_dead(&*host, d.player) && d.waited < RESPAWN_WAIT_TICKS {
                d.waited += 1;
                self.deferred.lock().unwrap_or_else(|e| e.into_inner()).push(d);
            } else {
                if is_dead(&*host, d.player) {
                    // The player did not click Respawn in time: respawn them, then apply.
                    respawn(host, d.player);
                }
                let ok = apply(host, d.player, &d.plan);
                core::applied(d.token, ok);
            }
        }
        for action in core::tick(&players) {
            match action {
                core::Action::Apply { player, plan, token } => {
                    if is_dead(&*host, player) {
                        self.deferred
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(Deferred { player, plan, token, waited: 0 });
                    } else {
                        let ok = apply(host, player, &plan);
                        core::applied(token, ok);
                    }
                }
                core::Action::Capture { player, token } => {
                    let data = read_player(host, player);
                    core::captured(token, data);
                }
                core::Action::Message { player: Some(p), text, overlay } => show(host, p, Text::literal(text), overlay),
                core::Action::Message { player: None, text, .. } => log(&text),
                // The JSON component as the game reads it (`text_from_json`); plain text if it does not parse.
                core::Action::Component { player: Some(p), text, json, overlay } => {
                    let line = match host.text_from_json(&json.to_string()) {
                        Ok(Some(line)) => line,
                        _ => Text::literal(text),
                    };
                    show(host, p, line, overlay);
                }
                core::Action::Component { player: None, text, .. } => log(&text),
                // The /inventory and /enderchest views as a native chest menu (`item_from_snbt`). A menu its viewer
                // may edit is remembered: `menu_clicked` carries the clicks out, `menu_closed` saves the contents.
                core::Action::OpenMenu { viewer, title, rows, items, edit } => {
                    let rows = rows.clamp(1, 6);
                    let stacks: Vec<Option<ItemStack>> = items
                        .iter()
                        .map(|i| i.as_ref().and_then(|i| host.item_from_snbt(&i.item.to_snbt())))
                        .collect();
                    match host.open_menu(viewer, rows, Text::literal(title), stacks, MenuReplace::CloseFirst) {
                        Ok(Some(window)) => {
                            if let Some(edit) = edit {
                                self.edit_menus.lock().unwrap_or_else(|e| e.into_inner()).push(EditMenu {
                                    viewer,
                                    window,
                                    edit,
                                    rows,
                                    items,
                                    changed: false,
                                    drag: None,
                                });
                            }
                        }
                        Ok(None) | Err(_) => log(&format!("menu for {viewer:032x} not opened")),
                    }
                }
            }
        }
    }

    // The clicks of an editable `/inventory` or `/enderchest` menu (`InventoryCommand` lets its viewer
    // take and put items); the menu moves nothing itself, so they are carried out here.
    fn menu_clicked(&self, host: &mut dyn ServerHost, event: &mut MenuClickedEvent) {
        let rows = {
            let menus = self.edit_menus.lock().unwrap_or_else(|e| e.into_inner());
            match menus.iter().find(|m| m.viewer == event.uuid && m.window == event.window) {
                Some(m) => m.rows,
                None => return,
            }
        };
        let own = usize::from(rows) * 9;
        let slot = usize::try_from(event.slot).ok().filter(|s| *s < own + 36);
        // A drag is collected over its start, its added slots and its end (mode 5); the end carries it out.
        let drag = if event.mode == 5 { self.drag_step(event.uuid, event.window, event.button, slot) } else { None };
        let Some(menu) = host.menu(event.uuid, event.window) else {
            return;
        };
        let moved = match (event.mode, drag, slot) {
            (5, Some(drag), _) => drag_carry(host, menu, &drag),
            (5, None, _) => false,
            (4, _, _) | (0, _, None) => throw_click(host, menu, event.uuid, slot, event.button, event.mode),
            (_, _, Some(slot)) => edit_click(host, menu, event.uuid, own, slot, event.button, event.mode),
            _ => false,
        };
        if !moved {
            return;
        }
        let items = menu_items(host, menu, rows);
        let mut menus = self.edit_menus.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = menus.iter_mut().find(|m| m.viewer == event.uuid && m.window == event.window) {
            m.items = items;
            m.changed = true;
        }
    }

    // The viewer closed an editable menu (or it was replaced, or they left): the new contents become a snapshot.
    fn menu_closed(&self, _: &mut dyn ServerHost, event: &mut MenuClosedEvent) {
        let closed = {
            let mut menus = self.edit_menus.lock().unwrap_or_else(|e| e.into_inner());
            menus.iter().position(|m| m.viewer == event.uuid && m.window == event.window).map(|i| menus.remove(i))
        };
        if let Some(menu) = closed {
            if menu.changed {
                core::on_menu_edited(menu.edit, menu.items);
            }
        }
    }

    fn permission_gather_nodes(&self, event: &mut PermissionGatherNodesEvent<'_>) {
        for (node, level) in permission_nodes() {
            let _ = event.nodes.add(
                boolean_node(&node),
                NodeDefault::Level(PermissionLevel::from_level(i32::from(level))),
            );
        }
    }

    fn register_commands(&self, _: &mut dyn ServerHost, event: &mut RegisterCommandsEvent<'_>) {
        // The public usages (`horizonsync`, `horizonsync about`) and the console-only ones (level 4) are open.
        // Every operator usage carries HuskSync's node (`horizonsync.command.*`, `permission_for`): see
        // register_node_commands. a player without the node gets vanilla's unknown command, as on Paper.
        for (usage, level) in core::command_usages() {
            // arismoko has no `player_name` argument kind; the core reads the name from the text anyway.
            // A name completes from the players online (`cmdkit`); the core reads the name from the text anyway.
            let usage = cmdkit::ask_names(&usage, "husksync");
            if level == 0 || level >= 4 {
                event.commands.push(Command::new(&usage));
                continue;
            }
            let literals: Vec<&str> = usage.split_whitespace().take_while(|w| !w.starts_with('<') && !w.starts_with('[')).collect();
            if core::permission_for(&literals.join(" ")).is_none() {
                event.commands.push(Command::new(&usage));
            }
        }
    }

    fn register_node_commands(&self, _: &mut dyn ServerHost, event: &mut RegisterNodeCommandsEvent<'_>) {
        for (usage, level) in core::command_usages() {
            let usage = cmdkit::ask_names(&usage, "husksync");
            if level == 0 || level >= 4 {
                continue;
            }
            let literals: Vec<&str> = usage.split_whitespace().take_while(|w| !w.starts_with('<') && !w.starts_with('[')).collect();
            if let Some((node, _)) = core::permission_for(&literals.join(" ")) {
                event.commands.push(Command::op(&usage, level).with_node(&boolean_node(&node)));
            }
        }
    }

    fn run_mod_command(&self, host: &mut dyn ServerHost, event: &mut RunModCommandEvent<'_>) -> Flow {
        let Some(label) = event.command.literals.first() else {
            return Flow::Continue;
        };
        if !labels().iter().any(|l| l == label) {
            return Flow::Continue;
        }
        let line = command_line(&*host, &event.command);
        let Some((node, _)) = core::permission_for(&line) else {
            return Flow::Continue;
        };
        let edit_node = core::edit_permission_for(&line);
        let (uuid, name, granted, edit, edit_all, dump) = match &event.source {
            CommandSource::Player { player, .. } => {
                // The node's default (`permission_gather_nodes`) decides unless the handler answers; the
                // bare command defaults to everyone. Any error is a denial.
                let mut has = |n: &str| player.permission_bool(&mut *host, &boolean_node(n)).unwrap_or(false);
                let granted = has(&node);
                let edit = match &edit_node {
                    Some(n) => has(n),
                    None => false,
                };
                // `/userdata view` shows the item buttons to who may edit both, the dump buttons to who may dump.
                let edit_all = has("husksync.command.inventory.edit") && has("husksync.command.enderchest.edit");
                let dump = has("husksync.command.userdata.dump");
                (Some(player.uuid()), player.name(&*host).unwrap_or_default(), granted, edit, edit_all, dump)
            }
            CommandSource::Console { .. } => (None, "CONSOLE".to_string(), true, edit_node.is_some(), true, true),
            // Command blocks and functions are not HuskSync's senders.
            _ => return Flow::Cancel,
        };
        // The core refuses a player below its operator level (2): 4 when the node is granted, 0 when
        // not, so the core answers the denial itself.
        let level = if granted { 4 } else { 0 };
        let sender = core::Sender { uuid, name, level, edit, edit_all, dump };
        if core::perform_command(sender, &line) {
            return Flow::Cancel;
        }
        // Off (`enabled` not `true`): answer instead of "unknown command".
        if !core::is_running() {
            let _ = host.commands().feedback(Text::literal(
                "HuskSync is switched off on this server (enabled = false). Nothing was run.",
            ));
            return Flow::Cancel;
        }
        Flow::Continue
    }

    fn player_command(&self, host: &mut dyn ServerHost, event: &mut PlayerCommandEvent<'_>) -> Flow {
        // Fields `player` and `command` follow the hook's documented arguments; not compiled yet.
        // blacklisted_commands_while_locked: a player whose data is loading may not run commands.
        if core::refuse_command(event.player, event.command) {
            return Flow::Cancel;
        }
        // An operator usage the player lacks the node for is not in their tree: the engine answers vanilla's
        // unknown command, as Paper does for a Bukkit command whose permission the sender lacks.
        Flow::Continue
    }

    // Save on death (HuskSync's `saveOnPlayerDeath`) with `items_to_save: DROPS`: the stacks the player
    // drops. A locked player drops nothing (`cancelPlayerEvent` clears the drops).
    fn living_drops(&self, host: &mut dyn ServerHost, event: &mut LivingDropsEvent<'_>) -> Flow {
        let Some(player) = event.player else {
            return Flow::Continue;
        };
        if !core::running() {
            return Flow::Continue;
        }
        // A fake player (a bot) has no synced data: its death takes no snapshot (it was a full
        // player read per bot death, 12 ms a tick with hundreds of bots fighting).
        if host.player(player).is_some_and(|p| p.is_fake(&*host) == Some(true)) {
            return Flow::Continue;
        }
        if core::is_locked(player) {
            event.drops.clear();
            return Flow::Continue;
        }
        // `BukkitEventListener.handlePlayerDeath`: with save_on_death on, the drops past the inventory's slots are
        // removed from the event before the snapshot is taken, so they are not dropped in the world either.
        if let Some(limit) = core::death_drop_limit() {
            event.drops.truncate(limit);
        }
        if core::death_saves_kept_items() {
            return Flow::Continue;
        }
        let items = stored_items(&*host, event.drops.iter().map(|drop| &drop.stack));
        if let Some(nbt) = read_player(host, player) {
            core::on_death(player, &nbt, items);
        }
        Flow::Continue
    }

    // `items_to_save: ITEMS_TO_KEEP`: what the player keeps, which is the whole inventory when
    // `keep_inventory` is on and nothing otherwise (Paper's `getItemsToKeep`). The inventory is still
    // intact where `ServerPlayer.die` starts.
    fn player_died(&self, host: &mut dyn ServerHost, event: &mut PlayerDiedEvent<'_>) {
        if !core::running() || !core::death_saves_kept_items() {
            return;
        }
        let Some(nbt) = read_player(host, event.player) else {
            return;
        };
        let keep = matches!(host.game_rule("keep_inventory"), Ok(GameRuleValue::Bool(true)));
        let items: Vec<core::StoredItem> =
            if keep { core::player::inventory_slots(&nbt).into_iter().flatten().collect() } else { Vec::new() };
        core::on_death(event.player, &nbt, items);
    }

    // ----- the lock while a player's data loads (BukkitLockedEventListener) -----

    fn break_block(&self, host: &mut dyn ServerHost, _: &mut BreakBlockEvent<'_>) -> Flow {
        acting_flow(&*host)
    }

    fn left_click_block(&self, host: &mut dyn ServerHost, _: &mut LeftClickBlockEvent) -> Flow {
        acting_flow(&*host)
    }

    fn right_click_block(&self, host: HostSide<'_>, _: &mut RightClickBlockEvent<'_>) -> Flow {
        match host {
            HostSide::Server(host) => acting_flow(&*host),
            _ => Flow::Continue,
        }
    }

    // Placing a block against air and clicking a block to place are both refused here; the
    // use-on hook covers the second case as before.
    fn use_item_on_block(&self, host: HostSide<'_>, _: &mut UseItemOnBlockEvent<'_>) -> Flow {
        match host {
            HostSide::Server(host) => acting_flow(&*host),
            _ => Flow::Continue,
        }
    }

    fn entity_place(&self, host: &mut dyn ServerHost, _: &mut EntityPlaceEvent) -> Flow {
        acting_flow(&*host)
    }

    fn attack_entity(&self, host: &mut dyn ServerHost, _: &mut AttackEntityEvent<'_>) -> Flow {
        acting_flow(&*host)
    }

    fn entity_interact(&self, host: HostSide<'_>, _: &mut EntityInteractEvent<'_>) -> Option<InteractionResult> {
        match host {
            HostSide::Server(host) => match acting_flow(&*host) {
                Flow::Cancel => Some(InteractionResult::Fail),
                _ => None,
            },
            _ => None,
        }
    }

    fn armor_stand_manipulate(&self, host: &mut dyn ServerHost, _: &mut ArmorStandManipulateEvent<'_>) -> Flow {
        acting_flow(&*host)
    }

    // Upstream made this a listener (`can_pickup`): False leaves the item for a locked player.
    fn item_picked_up(&self, host: &mut dyn ServerHost, event: &mut ItemPickedUpEvent<'_>) {
        if matches!(acting_flow(&*host), Flow::Cancel) {
            *event.can_pickup = TriState::False;
        }
    }

    fn container_opened(&self, host: &mut dyn ServerHost, _: &mut ContainerOpenedEvent<'_>) -> Flow {
        acting_flow(&*host)
    }

    fn item_toss(&self, host: &mut dyn ServerHost, _: &mut ItemTossEvent) -> Flow {
        acting_flow(&*host)
    }

    // A locked player takes no damage (`BukkitLockedEventListener.onPlayerTakeDamage`). The core keeps the
    // entity ids of the locked players (`tick`).
    fn living_incoming_damage(&self, _: &mut dyn LevelRandomHost, event: &mut LivingIncomingDamageEvent<'_>) -> Flow {
        if event.kind == "minecraft:player" && core::is_locked_entity(event.entity) { Flow::Cancel } else { Flow::Continue }
    }

    // A locked player launches no projectile (`onProjectileLaunch`). `player_launch_projectile` and `projectile_launch`
    // only listen, after the projectile exists, so the use that would launch it is refused instead: `right_click_item`
    // cancels before `Item.use` for the items that launch one (ender pearls stay allowed with
    // `allow_pearl_spawning_while_locked`, `core::refuse_launch`). Projectiles from dispensers or a mob are no player's.
    fn right_click_item(&self, host: HostSide<'_>, event: &mut RightClickItemEvent<'_>) -> Flow {
        let HostSide::Server(host) = host else { return Flow::Continue };
        let item = event.click.stack.item().id(&*host);
        if LAUNCHING_ITEMS.contains(&item.as_str()) && core::refuse_launch(event.click.player, item.as_str()) {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    // `BukkitLockedEventListener.onInventoryClick`: a locked player's click in their own inventory or a container is
    // cancelled (`container_click`, window 0 and block containers).
    fn container_click(&self, _: &mut dyn ServerHost, event: &mut ContainerClickEvent<'_>) -> Flow {
        if core::is_locked(event.player) { Flow::Cancel } else { Flow::Continue }
    }

    // `BukkitLockedEventListener.onPlayerAdvancement`: a locked player's completed advancement gets no toast,
    // announcement or reward (the progress itself stays; the sync writes it back with the rest of the data).
    fn player_advancement_done_cancel(&self, _: &mut dyn ServerHost, event: &mut PlayerAdvancementDoneCancelEvent<'_>) -> Flow {
        locked_flow(core::is_locked(event.player))
    }
}

/// The flow of a hook that only a locked player's action is cancelled in.
fn locked_flow(locked: bool) -> Flow {
    if locked { Flow::Cancel } else { Flow::Continue }
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    #[test]
    fn the_commands_of_husksync_are_in_the_tree() {
        let usages: Vec<String> = core::command_usages().into_iter().map(|(u, _)| u).collect();
        let paths = cmdkit::literal_paths(&usages);
        for want in [
            "husksync about", "husksync status", "husksync dump", "husksync reload", "husksync update", "husksync migrate",
            "userdata view", "userdata list", "userdata delete", "userdata save", "userdata restore", "userdata pin", "userdata dump",
            "userdata dump web", "userdata dump file", "playerdata view", "inventory", "openinv", "enderchest", "echest", "openechest",
        ] {
            assert!(paths.iter().any(|p| p == want), "{want}");
        }
        let words = ["userdata".to_owned(), "dump".to_owned(), "web".to_owned()];
        let values = [("username".to_owned(), "Alex".to_owned()), ("version".to_owned(), "v1".to_owned())];
        assert_eq!(cmdkit::rebuild_words(&usages, &words, &values), "userdata dump Alex v1 web");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_players_advancement_is_cancelled() {
        assert!(matches!(locked_flow(true), Flow::Cancel));
        assert!(matches!(locked_flow(false), Flow::Continue));
    }

    #[test]
    fn statistics_become_the_vanilla_document_and_back() {
        let doc = statistics_document(&[
            ("minecraft:mined", "minecraft:stone".into(), 5),
            ("minecraft:custom", "minecraft:jump".into(), 3),
            ("minecraft:mined", "minecraft:dirt".into(), 1),
        ]);
        let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(v["stats"]["minecraft:mined"]["minecraft:stone"], 5);
        assert_eq!(v["stats"]["minecraft:mined"]["minecraft:dirt"], 1);
        assert_eq!(v["stats"]["minecraft:custom"]["minecraft:jump"], 3);
        assert_eq!(statistics_document(&[]), r#"{"stats":{}}"#);
        let updates = statistic_updates(&v);
        assert_eq!(updates.len(), 3);
        assert!(updates.contains(&(StatType::Custom, "minecraft:jump".to_owned(), 3)));
        assert!(updates.contains(&(StatType::Mined, "minecraft:stone".to_owned(), 5)));
    }

    #[test]
    fn updates_skip_what_the_game_cannot_take() {
        let plan = serde_json::json!({ "stats": {
            "minecraft:used": { "minecraft:bread": 2, "minecraft:neg": -1, "minecraft:huge": 99999999999i64 },
            "minecraft:unknown": { "minecraft:x": 1 }
        }, "DataVersion": 5023 });
        assert_eq!(statistic_updates(&plan), vec![(StatType::Used, "minecraft:bread".to_owned(), 2)]);
        assert!(statistic_updates(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn menu_clicks_carried_out_are_the_vanilla_kinds_with_their_buttons() {
        assert!(carried_click(0, 0) && carried_click(0, 1));
        assert!(carried_click(1, 0) && carried_click(1, 1));
        assert!(!carried_click(0, 2));
        assert!(carried_click(2, 0) && carried_click(2, 8) && carried_click(2, 40));
        assert!(!carried_click(2, 9) && !carried_click(2, 39));
        assert!(carried_click(6, 0) && !carried_click(6, 1));
        assert!(!carried_click(4, 0), "throws are not carried out");
        assert!(!carried_click(3, 2), "the middle button is not carried out");
    }

    #[test]
    fn a_stack_larger_than_the_game_allows_is_split_into_free_slots_and_nothing_is_lost() {
        #[derive(Debug, Clone, PartialEq)]
        struct Sword(u32);
        impl Pile for Sword {
            fn pieces(&self) -> u32 {
                self.0
            }
            fn with_pieces(&self, count: u32) -> Option<Self> {
                Some(Sword(count))
            }
        }
        let mut slots: Vec<Option<Sword>> = vec![None; 7];
        let snapshot = vec![Some(Sword(2)), None, Some(Sword(3)), None, None, Some(Sword(1)), None];
        // Slots 5 and 6 stand for the armour: free slots are only looked for below 5.
        write_slots("test", snapshot, 5, |slot, stack: Option<Sword>| {
            let fits = stack.as_ref().is_none_or(|s| s.0 <= 1);
            if fits {
                slots[slot] = stack;
            }
            fits
        });
        let counts: Vec<u32> = slots.iter().map(|s| s.as_ref().map_or(0, |s| s.0)).collect();
        assert_eq!(counts, [1, 1, 1, 1, 1, 1, 0]);
    }

    #[test]
    fn drag_shares_the_cursor_evenly_on_a_left_drag_and_one_each_on_a_right_one() {
        assert_eq!(drag_share(10, 3, true), 3);
        assert_eq!(drag_share(10, 3, false), 1);
        assert_eq!(drag_share(2, 3, true), 0);
        assert_eq!(drag_share(5, 0, true), 0);
        assert_eq!(drag_share(64, 4, true), 16);
    }
}
