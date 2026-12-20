//! `ORB_BEHAVIOR_NOT_FOUND` names a retired behavior's replacement from the installed package's
//! `behaviors/retired.json`; an unknown name keeps the install suggestion.

use orbital_compiler::loader::retired_behavior;
use orbital_core_base::behavior_packages::{BehaviorPackage, RegistrySource};

fn package_with_retired(json: &str) -> (tempfile::TempDir, BehaviorPackage) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("behaviors")).unwrap();
    std::fs::write(dir.path().join("behaviors/retired.json"), json).unwrap();
    let pkg = BehaviorPackage {
        name: "@almadar/std".to_string(),
        version: "1.0.0".to_string(),
        prefix: "almadar-std".to_string(),
        root: dir.path().to_path_buf(),
        registry: RegistrySource::Live(dir.path().join("behaviors/lolo")),
        files: Vec::new(),
        lolo_source: None,
        vectors: None,
        sidecars: vec![],
        language_range: ">=0.0.0".to_string(),
        std_peer_range: None,
        core_range: None,
        is_link: false,
    };
    (dir, pkg)
}

const RETIRED: &str = r#"{"std-mock-seed-marks":{"replacement":"std-dev-persona-info","since":"2026-12-20","reason":"G-CROSS-1216: seeding on load is retired"}}"#;

#[test]
fn a_retired_behavior_is_refused_naming_its_replacement() {
    let (_dir, pkg) = package_with_retired(RETIRED);
    let retired = retired_behavior(&[pkg], "std-mock-seed-marks").expect("reads").expect("listed name is retired");
    assert_eq!(
        retired.message("std-mock-seed-marks"),
        "Behavior 'std-mock-seed-marks' was retired (2026-12-20): G-CROSS-1216: seeding on load is retired"
    );
    assert_eq!(retired.suggestion(), "Compose `std/behaviors/std-dev-persona-info` instead");
}

#[test]
fn control_an_unknown_behavior_keeps_the_install_suggestion() {
    let (_dir, pkg) = package_with_retired(RETIRED);
    assert_eq!(retired_behavior(&[pkg], "std-never-existed"), Ok(None));
    assert_eq!(retired_behavior(&[], "std-mock-seed-marks"), Ok(None));
}

#[test]
fn edge_a_malformed_retired_list_is_an_error_naming_the_file_not_an_empty_list() {
    let (_dir, pkg) = package_with_retired("{ not json");
    let error = retired_behavior(&[pkg], "std-mock-seed-marks").expect_err("malformed list");
    assert!(error.contains("behaviors/retired.json"), "{error}");
}
