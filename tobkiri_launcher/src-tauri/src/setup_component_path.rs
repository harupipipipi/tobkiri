/// Fixed path inside the sealed Launcher runtime resource tree.
pub const RESOURCE: &str = "native-setup/component.wasm";
pub const MAX_COMPONENT_BYTES: u64 = 32 * 1024 * 1024;

/// Fixed companion closure inside the same sealed Launcher resources.
pub const CORE_SETUP_DIR: &str = "bundled/core-setup";
pub const CORE_PROFILE_FILE: &str = "profile.json";
pub const CORE_PROFILE_RESOURCE: &str = "bundled/core-setup/profile.json";
pub const CORE_PACK_DIR: &str = "packs";
pub const MAX_CORE_PROFILE_BYTES: u64 = 1024 * 1024;
// Match the existing staged Registry archive bound. Pack verification streams
// to private snapshots instead of reserving their aggregate bytes in memory.
pub const MAX_CORE_PACK_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_CORE_PACKS: usize = 128;

pub fn valid_core_pack_file(name: &str) -> bool {
    name.len() <= 128
        && name.ends_with(".tpk")
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}
