//! A use whose diff binding does not instantiate stays inline instead of failing the compile (Friday chat).

use orbital_compiler::loader::LoaderConfig;
use orbital_compiler::phases::inline::InlineConfig;
use orbital_compiler::{compile_file, CompilerOptions};
use std::path::PathBuf;

#[test]
fn a_use_whose_diff_binding_does_not_instantiate_stays_inline_and_compiles() {
    orbital_compiler::loader::register_source_lowerer(|path, _, _| orbital_test_support::lower_lolo_file(path));
    let start = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let store = orbital_core_base::behavior_packages::user_store_dir().unwrap_or_else(|| start.clone());
    let packages = orbital_core_base::behavior_packages::discover(&start, &store).expect("packages discover");
    let options = CompilerOptions {
        skip_validation: true,
        comprehensive_validation: false,
        inline: InlineConfig { loader_config: LoaderConfig { packages, ..Default::default() }, ..Default::default() },
        ..Default::default()
    };
    let root = std::env::var("ALMADAR_ROOT").map(PathBuf::from).unwrap_or_else(|_| start.join("../../.."));
    let path = root.join("packages/almadar-behaviors/behaviors/lolo/app/organisms/std-realtime-chat.lolo");
    compile_file(&path, &options).expect("std-realtime-chat compiles");
}
