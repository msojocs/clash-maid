//! bundle 的路径校验：通过校验的文件写进工作目录时不能越界，也不能互相覆盖

#![no_main]

use std::collections::HashSet;
use std::path::{Component, Path};

use cm_service_ipc::bundle::{self, RESERVED};
use cm_service_ipc::{BundleFile, RuntimeBundle};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|paths: Vec<String>| {
    let files = paths.iter().map(|path| BundleFile { path: path.clone(), content: Vec::new(), seed: false }).collect();
    if bundle::validate(&RuntimeBundle { config_yaml: Vec::new(), files }).is_err() {
        return;
    }
    let mut seen = HashSet::new();
    for path in &paths {
        // 只由普通的文件名组成：没有根、`.` 和 `..`；Windows 的分隔符和盘符也没有
        assert!(Path::new(path).components().all(|c| matches!(c, Component::Normal(_))), "{path:?}");
        assert!(!path.contains(['\\', ':']), "{path:?}");
        assert!(!RESERVED.iter().any(|r| path.eq_ignore_ascii_case(r)), "{path:?}");
        // 不区分大小写也不重复
        assert!(seen.insert(path.to_lowercase()), "{path:?}");
    }
    // 没有一个文件同时是另一个文件的上级目录
    for path in &paths {
        let lower = path.to_lowercase();
        for (i, _) in lower.match_indices('/') {
            assert!(!seen.contains(&lower[..i]), "{path:?}");
        }
    }
});
