#![no_main]

use libfuzzer_sys::fuzz_target;
use unzippy::plan::{DEFAULT_MAX_DEPTH, DEFAULT_MAX_DIRS, PlanLimits, build_plan};
use unzippy::zip::parse_index_from_slice;

fuzz_target!(|data: &[u8]| {
    let max_index_mem = 4 * 1024 * 1024;
    let Ok(index) = parse_index_from_slice(data, max_index_mem) else {
        return;
    };
    let limits = PlanLimits {
        max_index_mem,
        max_depth: DEFAULT_MAX_DEPTH,
        max_dirs: DEFAULT_MAX_DIRS,
        max_output: Some(64 * 1024 * 1024),
    };
    let Ok(plan) = build_plan(&index, &limits) else {
        return;
    };

    // Containment invariants: no directory or entry may escape destination root.
    for dir in &plan.dirs[1..] {
        assert!(!dir.name.is_empty());
        assert_ne!(dir.name, ".");
        assert_ne!(dir.name, "..");
        assert!(!dir.name.contains('/'));
        assert!(!dir.name.contains('\\'));
        assert!(!dir.name.contains('\0'));
        assert!((dir.parent as usize) < plan.dirs.len());
    }
    for entry in &plan.entries {
        assert!((entry.parent_dir as usize) < plan.dirs.len());
        if !entry.is_dir {
            assert!(!entry.file_name.is_empty());
            assert_ne!(entry.file_name, ".");
            assert_ne!(entry.file_name, "..");
            assert!(!entry.file_name.contains('/'));
            assert!(!entry.file_name.contains('\\'));
            assert!(!entry.file_name.contains('\0'));
        }
        assert!(entry.comp_size <= entry.next_lfh_offset);
        assert!(entry.lfh_offset <= entry.next_lfh_offset);
        assert!(entry.next_lfh_offset <= index.cd_start);
    }
});
