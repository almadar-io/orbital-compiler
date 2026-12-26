//! One program resolve shares its loaded files and each imported behavior's
//! inlined result across every orbital and every lazy behavior. Sharing must
//! change nothing: each piece resolves exactly as it would alone.

use orbital_compiler::phases::inline::{inline_schema_with_orbital_diagnostics, InlineConfig};
use orbital_compiler::phases::lazy::{compile_lazy_as_routes, resolve_program_with_path};
use orbital_compiler::phases::parse::parse_file;
use orbital_compiler::phases::{resolve_schema_with_path, CompilerOptions};
use orbital_core_base::schema::{Orbital, OrbitalSchema};
use std::path::{Path, PathBuf};

const LEAF: &str = r#"{
  "name": "leaf",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Leaf",
      "entity": { "name": "LeafState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        { "name": "LeafView", "linkedEntity": "LeafState", 
          "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [],
            "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "Leaf" }] ] } ] } }
      ],
      "pages": [ { "name": "LeafPage", "path": "/leaf", "traits": [ { "ref": "LeafView" } ] } ]
    }
  ]
}"#;

/// `post` imports `leaf` with a call-site config knob `leaf` never declares,
/// so every inline of `post` records one `uses` config site.
const POST: &str = r#"{
  "name": "post",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Post",
      "uses": [ { "from": "./leaf.orb", "as": "L", "config": { "bogus": { "type": "number", "default": 1 } } } ],
      "entity": { "name": "PostState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        { "name": "PostView", "linkedEntity": "PostState", 
          "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [],
            "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "Why we started" }] ] } ] } }
      ],
      "pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostView" } ] } ]
    }
  ]
}"#;

const OTHER: &str = r#"{
  "name": "other",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Other",
      "entity": { "name": "OtherState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        { "name": "OtherView", "linkedEntity": "OtherState", 
          "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [],
            "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "Other" }] ] } ] } }
      ],
      "pages": [ { "name": "OtherPage", "path": "/other", "traits": [ { "ref": "OtherView" } ] } ]
    }
  ]
}"#;

fn reference(
    name: &str,
    from: &str,
    alias: &str,
    upstream: &str,
    page_from: &str,
    page_to: &str,
    lazy: bool,
) -> String {
    format!(
        r#"{{
      "name": "{name}",
      "uses": [ {{ "from": "{from}", "as": "{alias}"{lazy} }} ],
      "entity": "{alias}.orbitals.{upstream}.entity",
      "traits": [],
      "reference": {{ "ref": "{alias}.orbitals.{upstream}", "pages": {{ "{page_from}": "{page_to}" }} }}
    }}"#,
        lazy = if lazy { r#", "lazy": true"# } else { "" }
    )
}

struct Program {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn program(orbitals: &[String], locales: bool) -> Program {
    let dir = tempfile::TempDir::new().expect("temp dir");
    for (file, body) in [("leaf.orb", LEAF), ("post.orb", POST), ("other.orb", OTHER)] {
        std::fs::write(dir.path().join(file), body).expect("write behavior");
    }
    let path = dir.path().join("site.orb");
    let locales = if locales {
        r#", "locales": ["en"]"#
    } else {
        ""
    };
    let body = format!(
        r#"{{ "name": "site", "version": "1.0.0"{locales}, "orbitals": [ {} ] }}"#,
        orbitals.join(",")
    );
    std::fs::write(&path, body).expect("write site");
    Program { _dir: dir, path }
}

fn resolved(path: &Path) -> OrbitalSchema {
    resolve_schema_with_path(
        parse_file(path).expect("parses"),
        &CompilerOptions::default(),
        Some(path),
    )
    .expect("resolves")
}

/// Fixtures carry no identity ledger, so each resolve mints fresh ids; compare everything else.
fn without_ids(value: serde_json::Value) -> serde_json::Value {
    fn is_identity_key(k: &str) -> bool {
        k == "id"
            || k == "sourcePage"
            || k == "ledger"
            || k == "schemaVersion"
            || k.ends_with("Id")
            || k.ends_with("Ids")
    }
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .filter(|(k, _)| !is_identity_key(k))
                .map(|(k, v)| (k, without_ids(v)))
                .collect(),
        ),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(without_ids).collect())
        }
        other => other,
    }
}

/// The linked orbital (what every host reads, EXEC-LOAD-4) as JSON, its imports written relative to the program's
/// directory: resolution anchors a relative import to the file it names (G-CROSS-358), and two programs in different
/// directories name the same sibling.
fn orbital_json(schema: &OrbitalSchema, name: &str, program: &Path) -> serde_json::Value {
    let mut schema = schema.clone();
    orbital_core_eval::link::link(&mut schema).expect("links");
    let orbital: &Orbital = schema
        .orbitals
        .iter()
        .find(|o| o.name == name)
        .expect("orbital present");
    let dir = format!("{}/", std::path::absolute(program.parent().expect("a program directory")).expect("absolute").display());
    let mut json = without_ids(serde_json::to_value(orbital).expect("serializes"));
    for decl in json["uses"].as_array_mut().into_iter().flatten() {
        if let Some(from) = decl["from"].as_str().and_then(|f| f.strip_prefix(&dir)).map(|rest| format!("./{rest}")) {
            decl["from"] = serde_json::Value::String(from);
        }
    }
    json
}

fn blog(name: &str, to: &str) -> String {
    reference(name, "./post.orb", "Why", "Post", "/post", to, false)
}

#[test]
fn an_orbital_that_reuses_an_import_resolves_as_it_would_alone() {
    let both = program(&[blog("BlogA", "/a"), blog("BlogB", "/b")], false);
    let only_b = program(&[blog("BlogB", "/b")], false);
    assert_eq!(
        orbital_json(&resolved(&both.path), "BlogB", &both.path),
        orbital_json(&resolved(&only_b.path), "BlogB", &only_b.path)
    );
}

#[test]
fn control_the_first_user_of_an_import_is_unchanged_too() {
    let both = program(&[blog("BlogA", "/a"), blog("BlogB", "/b")], false);
    let only_a = program(&[blog("BlogA", "/a")], false);
    assert_eq!(
        orbital_json(&resolved(&both.path), "BlogA", &both.path),
        orbital_json(&resolved(&only_a.path), "BlogA", &only_a.path)
    );
}

fn uses_config_site_count(p: &Program) -> usize {
    let mut schema = parse_file(&p.path).expect("parses");
    let (mut orbital_diags, mut uses_diags) = (Vec::new(), Vec::new());
    inline_schema_with_orbital_diagnostics(
        &mut schema,
        &InlineConfig::default(),
        Some(&p.path),
        &mut orbital_diags,
        &mut uses_diags,
    )
    .expect("inlines");
    uses_diags.iter().filter(|d| d.alias == "L").count()
}

#[test]
fn every_use_of_an_import_still_records_its_uses_config_sites() {
    let one = uses_config_site_count(&program(&[blog("BlogA", "/a")], false));
    assert!(
        one >= 1,
        "post's own `uses` config call site is recorded"
    );
    let two =
        uses_config_site_count(&program(&[blog("BlogA", "/a"), blog("BlogB", "/b")], false));
    assert_eq!(two, 2 * one);
}

fn lazy_program() -> Program {
    program(
        &[
            reference("BlogA", "./post.orb", "Why", "Post", "/post", "/a", true),
            reference("BlogB", "./post.orb", "Why", "Post", "/post", "/b", true),
            reference(
                "Elsewhere",
                "./other.orb",
                "O",
                "Other",
                "/other",
                "/elsewhere",
                true,
            ),
        ],
        true,
    )
}

#[test]
fn each_lazy_behavior_resolves_as_it_does_imported_eagerly() {
    let p = lazy_program();
    let (_, lazy, _) = resolve_program_with_path(parse_file(&p.path).unwrap(), &CompilerOptions::default(), Some(&p.path)).expect("resolves");
    let mut eager = parse_file(&p.path).unwrap();
    compile_lazy_as_routes(&mut eager);
    let eager = resolve_schema_with_path(eager, &CompilerOptions::default(), Some(&p.path)).expect("eager");
    assert!(!lazy.is_empty());
    for child in &lazy {
        let alone = eager.orbitals.iter().find(|o| o.name == child.orbital).expect("the eager program holds it");
        assert_eq!(
            without_ids(serde_json::to_value(&child.schema.orbitals[0]).unwrap()),
            without_ids(serde_json::to_value(alone).unwrap()),
            "{}",
            child.orbital
        );
    }
}

#[test]
fn resolution_puts_each_programs_own_messages_in_it() {
    let p = lazy_program();
    let dir = p.path.parent().unwrap();
    std::fs::create_dir_all(dir.join("locales/en")).unwrap();
    std::fs::write(dir.join("locales/en/post.json"), r#"{"title":"Why"}"#).unwrap();
    std::fs::write(dir.join("locales/en/other.json"), r#"{"title":"Elsewhere"}"#).unwrap();
    std::fs::write(dir.join("post.orb"), POST.replace(r#""content": "Why we started""#, r#""content": ["i18n/t", "post:title"]"#)).unwrap();
    std::fs::write(dir.join("other.orb"), OTHER.replace(r#""content": "Other""#, r#""content": ["i18n/t", "other:title"]"#)).unwrap();
    let (importer, lazy, _) = resolve_program_with_path(
        parse_file(&p.path).unwrap(),
        &CompilerOptions::default(),
        Some(&p.path),
    )
    .expect("resolves");
    let messages = |name: &str| {
        lazy.iter()
            .find(|l| l.orbital == name)
            .and_then(|l| l.schema.messages.clone())
            .expect("messages")
    };
    assert_eq!(messages("BlogA")["en"].get("post:title").map(String::as_str), Some("Why"));
    let elsewhere = messages("Elsewhere");
    assert_eq!(elsewhere["en"].get("other:title").map(String::as_str), Some("Elsewhere"));
    assert!(elsewhere["en"].get("post:title").is_none(), "control: no text from another lazy behavior: {elsewhere:?}");
    let own = importer.messages.unwrap_or_default();
    assert!(own.get("en").is_none_or(|en| en.get("post:title").is_none() && en.get("other:title").is_none()), "text only lazy pages use leaves the importer: {own:?}");
}

#[test]
fn edge_a_catalog_that_does_not_parse_fails_the_resolve_naming_it() {
    let p = lazy_program();
    let dir = p.path.parent().unwrap();
    std::fs::create_dir_all(dir.join("locales/en")).unwrap();
    std::fs::write(dir.join("locales/en/post.json"), "{ broken").unwrap();
    let error = resolve_program_with_path(
        parse_file(&p.path).unwrap(),
        &CompilerOptions::default(),
        Some(&p.path),
    )
    .err()
    .expect("a broken catalog fails");
    assert!(error.to_string().contains("post.json"), "{error}");
}

/// A lazy cache that holds its entries in memory.
#[derive(Default)]
struct MemoryLazyCache {
    entries: std::sync::Mutex<std::collections::HashMap<String, orbital_compiler::phases::lazy::CachedLazy>>,
}

impl orbital_compiler::phases::lazy::LazyResolveCache for MemoryLazyCache {
    fn get(&self, key: &str) -> Option<orbital_compiler::phases::lazy::CachedLazy> {
        self.entries.lock().unwrap().get(key).cloned()
    }
    fn put(&self, _slot: &str, key: &str, entry: orbital_compiler::phases::lazy::CachedLazyRef<'_>) {
        self.entries.lock().unwrap().insert(key.to_string(), entry.to_owned_entry());
    }
}

/// Two lazy blogs over `post` (which imports `leaf`), and an eager orbital over `other`.
fn lazy_blogs() -> Program {
    program(
        &[
            reference("BlogA", "./post.orb", "Why", "Post", "/post", "/a", true),
            reference("BlogB", "./post.orb", "Why", "Post", "/post", "/b", true),
            reference("Oth", "./other.orb", "O", "Other", "/other", "/oth", false),
        ],
        false,
    )
}

#[test]
fn each_lazy_behavior_is_stored_under_a_key_naming_its_resolved_program() {
    let site = lazy_blogs();
    let cache = std::sync::Arc::new(MemoryLazyCache::default());
    let options = CompilerOptions {
        lazy_cache: orbital_compiler::phases::lazy::LazyCache(Some(cache.clone() as std::sync::Arc<dyn orbital_compiler::phases::lazy::LazyResolveCache>)),
        ..CompilerOptions::default()
    };
    let (_, lazy, _) = resolve_program_with_path(parse_file(&site.path).unwrap(), &options, Some(&site.path)).expect("resolves");
    assert_eq!(lazy.len(), 2);
    for child in &lazy {
        let key = child.cache_key.as_deref().expect("a stored behavior names its key");
        let stored = orbital_compiler::phases::lazy::LazyResolveCache::get(cache.as_ref(), key).expect("stored");
        assert_eq!(serde_json::to_value(&stored.resolved.schema).unwrap(), serde_json::to_value(&child.schema).unwrap(), "{}", child.orbital);
    }
    let (_, again, _) = resolve_program_with_path(parse_file(&site.path).unwrap(), &options, Some(&site.path)).expect("resolves");
    assert_eq!(again.iter().map(|c| c.cache_key.clone()).collect::<Vec<_>>(), lazy.iter().map(|c| c.cache_key.clone()).collect::<Vec<_>>(), "the same program stores under the same keys");
}

#[test]
fn control_without_a_lazy_cache_nothing_names_a_key() {
    let site = lazy_blogs();
    let (_, lazy, _) = resolve_program_with_path(parse_file(&site.path).unwrap(), &CompilerOptions::default(), Some(&site.path)).expect("resolves");
    assert!(lazy.iter().all(|c| c.cache_key.is_none()));
}

fn describing_stub(value: &serde_json::Value, _from: Option<&Path>, _reads: &orbital_core_base::read_set::ReadRecorder) -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({ "value": value }))
}

/// `post` with a literal `behavior/describe` on INIT, which resolution answers at build time.
fn describing_post() -> String {
    POST.replace(
        r#""events": [],"#,
        r#""events": [ { "key": "DESCRIBED", "name": "Described" }, { "key": "DESCRIBE_FAILED", "name": "Describe failed" } ],"#,
    )
    .replace(
        r#"["render-ui", "main", { "type": "typography", "content": "Why we started" }] ]"#,
        r#"["render-ui", "main", { "type": "typography", "content": "Why we started" }], ["behavior/describe", { "behavior": "std/std-door", "trait": "Door" }, { "emit": { "success": "DESCRIBED", "failure": "DESCRIBE_FAILED" } }] ]"#,
    )
}

#[test]
fn a_lazy_behavior_holds_what_the_resolve_answers_for_it_build_time_answers_included() {
    orbital_compiler::phases::reflect::register_trait_describer(describing_stub);
    let site = lazy_blogs();
    let post = describing_post();
    assert!(post.contains("behavior/describe") && post.contains("DESCRIBE_FAILED"), "the fixture edit applied");
    std::fs::write(site.path.parent().expect("a program directory").join("post.orb"), post).expect("write post");
    let (_, lazy, _) = resolve_program_with_path(parse_file(&site.path).unwrap(), &CompilerOptions::default(), Some(&site.path)).expect("resolves");
    assert_eq!(lazy.len(), 2);
    for child in &lazy {
        let text = serde_json::to_string(&child.schema).unwrap();
        assert!(!text.contains(r#"["behavior/describe","#), "the resolve answers {}'s literal describe: {text}", child.orbital);
    }
}

/// `post` whose trait holds a text in a knob and draws it from a record, never through a literal `i18n/t` call.
fn post_with_a_text_knob() -> String {
    POST.replace(
        r#""name": "PostView", "linkedEntity": "PostState", "#,
        r#""name": "PostView", "linkedEntity": "PostState", "config": { "label": { "type": "MessageKey", "default": "post:title" } },"#,
    )
}

#[test]
fn a_text_held_by_a_shared_traits_own_knob_stays_with_the_program_and_with_the_lazy_page_that_use_it() {
    let p = program(
        &[
            reference("BlogA", "./post.orb", "Why", "Post", "/post", "/a", false),
            reference("BlogB", "./post.orb", "Why", "Post", "/post", "/b", false),
            reference("BlogC", "./post.orb", "Later", "Post", "/post", "/c", true),
            reference("Elsewhere", "./other.orb", "O", "Other", "/other", "/elsewhere", true),
        ],
        true,
    );
    let dir = p.path.parent().unwrap();
    std::fs::create_dir_all(dir.join("locales/en")).unwrap();
    std::fs::write(dir.join("locales/en/post.json"), r#"{"title":"Why"}"#).unwrap();
    std::fs::write(dir.join("post.orb"), post_with_a_text_knob()).unwrap();
    let (importer, lazy, _) = resolve_program_with_path(parse_file(&p.path).unwrap(), &CompilerOptions::default(), Some(&p.path)).expect("resolves");
    let shared = |schema: &OrbitalSchema| schema.orbitals.iter().flat_map(|o| &o.traits).any(|t| matches!(t, orbital_core_base::schema::TraitReference::Bound { .. }));
    let title = |schema: &OrbitalSchema| schema.messages.as_ref().and_then(|m| m.get("en")).and_then(|en| en.get("post:title")).cloned();
    let page = |name: &str| &lazy.iter().find(|l| l.orbital == name).expect("a lazy page").schema;
    assert!(shared(&importer) && shared(page("BlogC")), "the fixture must hold the trait as one shared body");
    assert_eq!(title(&importer).as_deref(), Some("Why"), "the program draws it");
    assert_eq!(title(page("BlogC")).as_deref(), Some("Why"), "the lazy page draws it");
    assert_eq!(title(page("Elsewhere")), None, "control: a page that does not use it carries no copy");
}
