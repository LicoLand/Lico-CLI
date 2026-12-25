//! Minimal `#![no_std]` WebAssembly migration guest compiled to
//! `wasm32-unknown-unknown` and executed inside `wasmi` by `lico-migrator`.
//!
//! Zero WASI, zero filesystem, zero network, zero clock/env imports:
//! communicates exclusively through the bounded `licoup` host ABI.
//!
//! Build baseline:
//!   rustc --target wasm32-unknown-unknown --crate-type cdylib -O \
//!     -C strip=symbols -C opt-level=z \
//!     --remap-path-prefix="$HOME"=/builder --remap-path-prefix="$PWD"=/workspace \
//!     crates/lico-migrator/guest/src/lib.rs \
//!     -o crates/lico-migrator/assets/builtin_migrator.wasm
//!
//! Build strategy test patch:
//!   rustc --target wasm32-unknown-unknown --crate-type cdylib -O \
//!     --cfg strategy_patch -C strip=symbols -C opt-level=z \
//!     --remap-path-prefix="$HOME"=/builder --remap-path-prefix="$PWD"=/workspace \
//!     crates/lico-migrator/guest/src/lib.rs \
//!     -o crates/lico-migrator/tests/fixtures/strategy_patch.wasm

#![no_std]

use core::arch::wasm32;
use core::panic::PanicInfo;
use core::ptr;
use core::slice;

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    wasm32::unreachable()
}

#[link(wasm_import_module = "licoup")]
unsafe extern "C" {
    fn licoup_source_list_tables() -> i64;
    fn licoup_source_query_json(
        sql_ptr: i32,
        sql_len: i32,
        params_ptr: i32,
        params_len: i32,
    ) -> i64;
    fn licoup_target_upsert_json(
        kind_ptr: i32,
        kind_len: i32,
        payload_ptr: i32,
        payload_len: i32,
    ) -> i32;
    fn licoup_log(level: i32, msg_ptr: i32, msg_len: i32);
}

const STATIC_HEAP_SIZE: usize = 256 * 1024;
const MAX_GROW_BYTES: usize = 64 * 1024 * 1024;

#[repr(align(8))]
struct HeapBuffer([u8; STATIC_HEAP_SIZE]);

static mut HEAP: HeapBuffer = HeapBuffer([0u8; STATIC_HEAP_SIZE]);
static mut HEAP_OFFSET: usize = 0;

/// Simple bump allocator exposed to the host so the host can copy JSON query
/// responses into guest linear memory without arbitrary host pointer guesses.
#[unsafe(no_mangle)]
pub extern "C" fn licoup_alloc(size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let size = size as usize;
    let aligned_size = (size + 7) & !7;
    unsafe {
        let base = ptr::addr_of_mut!(HEAP.0) as usize;
        let current = HEAP_OFFSET;
        let next = match current.checked_add(aligned_size) {
            Some(v) => v,
            None => return 0,
        };
        if next <= STATIC_HEAP_SIZE {
            HEAP_OFFSET = next;
            return (base + current) as i32;
        }
        // Grow linear memory as needed for large query responses.
        let pages_needed = aligned_size.div_ceil(65_536);
        let current_pages = wasm32::memory_size(0);
        if current_pages.saturating_add(pages_needed).saturating_mul(65_536) > MAX_GROW_BYTES {
            return 0;
        }
        let prev_pages = wasm32::memory_grow(0, pages_needed);
        if prev_pages == usize::MAX {
            return 0;
        }
        (prev_pages * 65_536) as i32
    }
}

fn unpack_ptr_len(packed: i64) -> Option<&'static [u8]> {
    if packed <= 0 {
        return None;
    }
    let ptr = ((packed as u64) >> 32) as usize;
    let len = (packed as u32) as usize;
    if ptr == 0 {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    unsafe { Some(slice::from_raw_parts(ptr as *const u8, len)) }
}

fn log_info(msg: &str) {
    unsafe {
        licoup_log(0, msg.as_ptr() as i32, msg.len() as i32);
    }
}

/// Check whether `name` appears as a JSON string element in a flat JSON array
/// such as `["principals","conversations"]`.
fn json_array_contains_string(json: &[u8], target: &[u8]) -> bool {
    let mut i = 0;
    while i < json.len() {
        if json[i] == b'"' {
            let start = i + 1;
            let mut end = start;
            let mut escaped = false;
            while end < json.len() {
                let b = json[end];
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    break;
                }
                end += 1;
            }
            if end < json.len() && &json[start..end] == target {
                return true;
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    false
}

/// Iterate over top-level elements of a JSON array of objects, invoking `f`
/// with the exact byte slice of each `{...}` object.
fn for_each_json_object(json: &[u8], mut f: impl FnMut(&[u8]) -> i32) -> i32 {
    let mut i = 0;
    while i < json.len() && json[i] != b'[' {
        i += 1;
    }
    if i >= json.len() {
        return 0;
    }
    i += 1;

    while i < json.len() {
        while i < json.len() && matches!(json[i], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            i += 1;
        }
        if i >= json.len() || json[i] == b']' {
            break;
        }
        if json[i] != b'{' {
            return -10;
        }
        let start = i;
        let mut depth: usize = 0;
        let mut in_string = false;
        let mut escaped = false;
        while i < json.len() {
            let b = json[i];
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
            } else {
                match b {
                    b'"' => in_string = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        if depth != 0 {
            return -11;
        }
        let rc = f(&json[start..i]);
        if rc < 0 {
            return rc;
        }
    }
    0
}

fn migrate_table(tables_json: &[u8], table: &str, sql: &str) -> i32 {
    if !json_array_contains_string(tables_json, table.as_bytes()) {
        return 0;
    }
    let empty_params = b"[]";
    let packed = unsafe {
        licoup_source_query_json(
            sql.as_ptr() as i32,
            sql.len() as i32,
            empty_params.as_ptr() as i32,
            empty_params.len() as i32,
        )
    };
    let Some(rows_json) = unpack_ptr_len(packed) else {
        return -20;
    };

    #[cfg(strategy_patch)]
    let mut patched_buf = [0u8; 64 * 1024];

    for_each_json_object(rows_json, |row_json| {
        #[cfg(strategy_patch)]
        if table == "conversations" {
            if let Some(len) = inject_strategy_revision(row_json, &mut patched_buf) {
                return unsafe {
                    licoup_target_upsert_json(
                        table.as_ptr() as i32,
                        table.len() as i32,
                        patched_buf.as_ptr() as i32,
                        len as i32,
                    )
                };
            }
        }
        unsafe {
            licoup_target_upsert_json(
                table.as_ptr() as i32,
                table.len() as i32,
                row_json.as_ptr() as i32,
                row_json.len() as i32,
            )
        }
    })
}

/// Hot-patch v2 example transformation: marks migrated conversation rows whose
/// `strategy_revision` is absent with `"hot-patch-v2"` without modifying titles
/// or message contents.
#[cfg(strategy_patch)]
fn inject_strategy_revision(src: &[u8], dst: &mut [u8]) -> Option<usize> {
    if src.len() < 2 || src[0] != b'{' {
        return None;
    }
    let needle = b"\"strategy_revision\":null";
    if let Some(pos) = find_bytes(src, needle) {
        let replacement = b"\"strategy_revision\":\"hot-patch-v2\"";
        let total = src.len() - needle.len() + replacement.len();
        if total > dst.len() {
            return None;
        }
        dst[..pos].copy_from_slice(&src[..pos]);
        dst[pos..pos + replacement.len()].copy_from_slice(replacement);
        dst[pos + replacement.len()..total].copy_from_slice(&src[pos + needle.len()..]);
        return Some(total);
    }
    if find_bytes(src, b"\"strategy_revision\":").is_some() {
        return None;
    }
    let suffix = b",\"strategy_revision\":\"hot-patch-v2\"}";
    let total = src.len() - 1 + suffix.len();
    if total > dst.len() {
        return None;
    }
    dst[..src.len() - 1].copy_from_slice(&src[..src.len() - 1]);
    dst[src.len() - 1..total].copy_from_slice(suffix);
    Some(total)
}

#[cfg(strategy_patch)]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

const TABLES_AND_QUERIES: &[(&str, &str)] = &[
    ("principals", "SELECT * FROM principals"),
    ("conversations", "SELECT * FROM conversations"),
    ("memberships", "SELECT * FROM memberships"),
    ("membership_profiles", "SELECT * FROM membership_profiles"),
    ("events", "SELECT * FROM events"),
    ("event_parts", "SELECT * FROM event_parts"),
    ("room_blackboards", "SELECT * FROM room_blackboards"),
    (
        "room_blackboard_sections",
        "SELECT * FROM room_blackboard_sections",
    ),
    ("runtime_bindings", "SELECT * FROM runtime_bindings"),
    ("source_links", "SELECT * FROM source_links"),
];

#[unsafe(no_mangle)]
pub extern "C" fn licoup_run() -> i32 {
    #[cfg(not(strategy_patch))]
    log_info("builtin-migrator-v1");
    #[cfg(strategy_patch)]
    log_info("hot-patch-migrator-v2");

    let packed_tables = unsafe { licoup_source_list_tables() };
    let Some(tables_json) = unpack_ptr_len(packed_tables) else {
        return -1;
    };

    for &(table, sql) in TABLES_AND_QUERIES {
        let rc = migrate_table(tables_json, table, sql);
        if rc < 0 {
            return rc;
        }
    }
    0
}
