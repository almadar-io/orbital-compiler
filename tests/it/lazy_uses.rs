//! `uses lazy`: an `orbital X = Alias.orbitals.Y` reference through a lazy
//! alias resolves with its program and is then moved out into a program of
//! its own. The importer keeps only `lazyPages`.

use orbital_core_base::json_value::{from_json_value};
use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::lazy::resolve_program_with_path;
use orbital_compiler::phases::parse::parse_file;
use orbital_compiler::phases::{CompilerError, CompilerOptions};
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::schema::{LazyPage, LazyTrait, OrbitalSchema, PageRef};
use std::path::PathBuf;

const POST: &str = r#"{
  "name": "post",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Post",
      "entity": { "name": "PostState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "name": "PostView",
          "linkedEntity": "PostState",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "Why we started" }] ] }
            ]
          }
        }
      ],
      "pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostView" } ] } ]
    }
  ]
}"#;

fn home(uses: &str, trait_refs: &str) -> String {
    format!(
        r#"{{
      "name": "Home",
      "uses": [ {uses} ],
      "entity": {{ "name": "HomeState", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
      "traits": [
        {{
          "name": "HomeView",
          "linkedEntity": "HomeState",
          "stateMachine": {{
            "states": [ {{ "name": "idle", "isInitial": true }} ],
            "events": [],
            "transitions": [ {{ "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", {{ "type": "typography", "content": "Home" }}] ] }} ]
          }}
        }}{trait_refs}
      ],
      "pages": [ {{ "name": "HomePage", "path": "/", "traits": [ {{ "ref": "HomeView" }} ] }} ]
    }}"#
    )
}

fn blog(uses: &str, pages: &str) -> String {
    format!(
        r#"{{
      "name": "BlogWhy",
      "uses": [ {uses} ],
      "entity": "Why.orbitals.Post.entity",
      "traits": [],
      "reference": {{ "ref": "Why.orbitals.Post"{pages} }}
    }}"#
    )
}

const LAZY_USE: &str = r#"{ "from": "./post.orb", "as": "Why", "lazy": true }"#;
const EAGER_USE: &str = r#"{ "from": "./post.orb", "as": "Why" }"#;
const REMAP: &str = r#", "pages": { "/post": "/blog/why" }"#;

struct Site {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn site(orbitals: &[String], with_post: bool) -> Site {
    site_with(orbitals, with_post.then_some(POST))
}

fn site_with(orbitals: &[String], post: Option<&str>) -> Site {
    let dir = tempfile::TempDir::new().expect("temp dir");
    if let Some(post) = post {
        std::fs::write(dir.path().join("post.orb"), post).expect("write post");
    }
    let path = dir.path().join("site.orb");
    let body = format!(
        r#"{{ "name": "site", "version": "1.0.0", "orbitals": [ {} ] }}"#,
        orbitals.join(",")
    );
    std::fs::write(&path, body).expect("write site");
    Site { _dir: dir, path }
}

fn split(
    site: &Site,
) -> Result<
    (
        OrbitalSchema,
        Vec<orbital_compiler::phases::lazy::ResolvedLazy>,
    ),
    CompilerError,
> {
    split_schema(site, parse_file(&site.path).expect("site parses"))
}

fn split_schema(
    site: &Site,
    schema: OrbitalSchema,
) -> Result<(OrbitalSchema, Vec<orbital_compiler::phases::lazy::ResolvedLazy>), CompilerError> {
    resolve_program_with_path(schema, &CompilerOptions::default(), Some(&site.path))
        .map(|(schema, lazy, _)| (schema, lazy))
}

fn inline_code(err: CompilerError) -> &'static str {
    match err {
        CompilerError::Inline(e) => e.structured_code(),
        other => panic!("expected an inline error, got {other:?}"),
    }
}

#[test]
fn a_lazy_reference_is_split_out_and_its_pages_stay_on_the_importer() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (schema, lazy) = split(&s).expect("split");
    assert_eq!(
        schema
            .orbitals
            .iter()
            .map(|o| o.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Home"]
    );
    assert_eq!(
        schema.lazy_pages,
        Some(vec![LazyPage {
            path: "/blog/why".to_string(),
            orbital: orbital_core_base::schema::NonEmptyText::lit("BlogWhy"),
            orb_ref: orbital_core_base::schema::NonEmptyText::lit("lazy/BlogWhy.orb"),
            links: Vec::new(),
            protocol: None,
            after: Some(orbital_core_base::schema::NonEmptyText::lit("Home")),
            name: lazy[0].schema.orbitals.iter().flat_map(|o| o.pages.iter().flatten()).find_map(|p| match p {
                PageRef::Inline(def) => Some(orbital_core_base::schema::NonEmptyText::new(def.name.clone()).expect("a page has a name")),
                _ => None,
            }).expect("the lazy program has a page"),
            access: None,
            places: vec![orbital_core_base::schema::NonEmptyText::lit("BlogWhyPostView")],
            traits: vec![LazyTrait {
                name: orbital_core_base::schema::NonEmptyText::lit("BlogWhyPostView"),
                dispatch_mode: DispatchMode::PersistedAwaited,
                listens: Vec::new(),
                background_ticks: false,
                embeds: Vec::new()
            }],
            browser_stores: Default::default(),
        }])
    );
    assert_eq!(lazy.len(), 1);
    assert_eq!(lazy[0].orb_ref, "lazy/BlogWhy.orb");
    let pages: Vec<&str> = lazy[0]
        .schema
        .orbitals
        .iter()
        .flat_map(|o| o.pages.iter().flatten())
        .filter_map(|p| match p {
            PageRef::Inline(def) => Some(def.path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        pages,
        vec!["/blog/why"],
        "the remap applies inside the split schema"
    );
}

/// The main program states the browser-stored entities a lazy page brings, each with its store, so a browser opens them
/// before the page is read; the test above is the control: a `[runtime]` entity is not listed.
#[test]
fn a_lazy_page_states_its_browser_stored_entities_and_their_stores() {
    let post = POST.replace(r#""persistence": "runtime""#, r#""persistence": "persistent", "collection": "posts", "browser": true"#);
    assert_ne!(post, POST);
    let (schema, _) = split(&site_with(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], Some(&post))).expect("split");
    let text = serde_json::to_string(&schema).expect("writes");
    let read: OrbitalSchema = orbital_core_base::json_value::from_json_str(&text).expect("reads back");
    let stores: Vec<_> = read.lazy_pages.iter().flatten().flat_map(|page| page.browser_stores.values().cloned()).collect();
    assert_eq!(stores, vec!["posts".to_string()]);
}

/// A lazily used orbital's endpoint page (`protocol`, no route) splits out with its empty path, and the split program
/// reads back (P-086: `LazyPage.path` had been made non-empty, refusing every split boot page).
#[test]
fn a_lazy_orbitals_boot_page_splits_with_its_empty_path_and_reads_back() {
    let post = POST.replace(
        r#""pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostView" } ] } ]"#,
        r#""pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostView" } ] }, { "name": "PostBoot", "path": "", "protocol": "boot", "traits": [ { "ref": "PostView" } ] } ]"#,
    );
    assert_ne!(post, POST, "the fixture gained its boot page");
    let s = site_with(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], Some(&post));
    let (schema, _) = split(&s).expect("split");
    let pages = schema.lazy_pages.clone().expect("lazy pages");
    let boot: Vec<_> = pages.iter().filter(|p| p.protocol.as_deref() == Some("boot")).collect();
    assert_eq!(boot.len(), 1, "the boot page is listed: {pages:?}");
    assert_eq!(boot[0].path, "");
    let text = serde_json::to_string(&schema).expect("writes");
    let read: OrbitalSchema = orbital_core_base::json_value::from_json_str(&text).expect("the split program reads back");
    assert_eq!(read.lazy_pages, schema.lazy_pages);
}

fn linked_post() -> String {
    POST.replace(
        r#"[ ["render-ui", "main", { "type": "typography", "content": "Why we started" }] ]"#,
        r#"[ ["render-ui", "main", { "type": "typography", "content": "Why we started" }], ["navigate", "/next"], ["navigate", "/earlier"] ]"#,
    )
}

#[test]
fn the_links_of_a_lazy_page_are_serialized_sorted_and_survive_a_round_trip() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], false);
    std::fs::write(s.path.with_file_name("post.orb"), linked_post()).expect("write post");
    let (schema, _) = split(&s).expect("split");
    let json = serde_json::to_value(&schema).expect("serializes");
    assert_eq!(json["lazyPages"][0]["links"], serde_json::json!(["/earlier", "/next"]));
    let back: OrbitalSchema = from_json_value(&json).expect("reads back");
    assert_eq!(back.lazy_pages, schema.lazy_pages);
}

#[test]
fn control_a_lazy_page_with_no_links_carries_none_and_a_program_without_lazy_pages_has_no_lazy_pages() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (schema, _) = split(&s).expect("split");
    let json = serde_json::to_value(&schema).expect("serializes");
    assert!(json["lazyPages"][0].get("links").is_none(), "{json}");

    let eager = site(&[home(EAGER_USE, ""), blog(EAGER_USE, "")], true);
    let schema = parse_file(&eager.path).expect("site parses");
    let json = serde_json::to_value(&schema).expect("serializes");
    assert!(json.get("lazyPages").is_none(), "{json}");
}

#[test]
fn the_importer_holds_nothing_of_the_lazy_behavior() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (schema, lazy) = split(&s).expect("split");
    let json = serde_json::to_string(&schema).unwrap();
    assert!(!json.contains("Why we started"), "nothing of the lazy behavior stays in the importer");
    assert!(serde_json::to_string(&lazy[0].schema).unwrap().contains("Why we started"), "control: the lazy program holds it");
}

#[test]
fn control_an_eager_reference_is_inlined_and_nothing_is_split() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let (schema, lazy) = split(&s).expect("split");
    assert!(lazy.is_empty());
    assert_eq!(schema.lazy_pages, None);
    assert!(serde_json::to_string(&schema).unwrap().contains("Why we started"));
}

#[test]
fn composing_a_trait_from_a_lazy_import_into_an_eager_orbital_is_rejected() {
    let eager_trait = r#", { "ref": "Why.traits.PostView" }"#;
    let s = site(&[home(LAZY_USE, eager_trait), blog(LAZY_USE, REMAP)], true);
    assert_eq!(inline_code(split(&s).map(|_| ()).expect_err("eager use of a lazy alias")), "ORB_LAZY_EAGER_REF");
}

#[test]
fn inlining_a_lazy_reference_without_the_split_is_refused() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    let err =
        inline_schema(&mut schema, &InlineConfig::default(), Some(&s.path)).expect_err("unsplit");
    assert_eq!(err.structured_code(), "ORB_LAZY_NOT_SPLIT");
}

#[test]
fn edge_a_lazy_behavior_with_no_pages_is_rejected() {
    let no_pages = POST.replace(r#""pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostView" } ] } ]"#, r#""pages": []"#);
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, "")], false);
    std::fs::write(s.path.parent().unwrap().join("post.orb"), no_pages).unwrap();
    assert_eq!(
        inline_code(split(&s).expect_err("no pages")),
        "ORB_LAZY_NO_PAGES"
    );
}

#[test]
fn edge_a_missing_lazy_file_is_reported() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], false);
    let err = split(&s).expect_err("missing post");
    assert!(err.to_string().contains("post"), "{err}");
}

#[test]
fn the_compiled_path_compiles_the_lazy_pages_into_the_program() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let oir = orbital_compiler::phases::compile_file(&s.path, &CompilerOptions::default())
        .expect("compile");
    let mut paths: Vec<&str> = oir.pages.iter().map(|p| p.path.as_str()).collect();
    paths.sort();
    assert_eq!(
        paths,
        vec!["/", "/blog/why"],
        "each page is its own route chunk in the compiled app"
    );
}

/// A compiled client's own runtime (the browser store for `[persistent, local]` entities)
/// runs the program the compiled path compiled — lazy behaviors included — or a
/// browser-stored entity on a lazy page has no orbital to run (orb.almadar.io's docs
/// examples loaded forever).
#[test]
fn the_compiled_program_schema_carries_the_lazy_orbitals() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let schema = parse_file(&s.path).expect("site parses");
    let program = orbital_compiler::phases::resolve_compiled_program_with_path(
        schema,
        &CompilerOptions::default(),
        Some(&s.path),
    )
    .expect("resolve");
    let mut names: Vec<&str> = program.orbitals.iter().map(|o| o.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["BlogWhy", "Home"]);
    assert_eq!(
        program.lazy_pages, None,
        "nothing is left to load separately"
    );
}

#[test]
fn control_the_compiled_program_schema_is_unchanged_without_lazy_uses() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let schema = parse_file(&s.path).expect("site parses");
    let program = orbital_compiler::phases::resolve_compiled_program_with_path(
        schema,
        &CompilerOptions::default(),
        Some(&s.path),
    )
    .expect("resolve");
    assert_eq!(program.orbitals.len(), 2);
    assert_eq!(program.lazy_pages, None);
}

#[test]
fn control_the_compiled_path_is_unchanged_without_lazy_uses() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let oir = orbital_compiler::phases::compile_file(&s.path, &CompilerOptions::default())
        .expect("compile");
    assert_eq!(oir.pages.len(), 2);
}

#[test]
fn the_split_schema_keeps_the_importers_egress() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    schema.egress = Some(vec!["https://analytics.example.com".into()]);
    let (_, artifacts) = split_schema(&s, schema).expect("split");
    assert_eq!(
        artifacts[0].schema.egress,
        Some(vec!["https://analytics.example.com".to_string()]),
        "a lazy behavior's calls reach the importer's declared origins"
    );
}

#[test]
fn the_split_schema_keeps_the_importers_declared_themes() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    schema.themes = Some(
        from_json_value(&serde_json::json!([
            "prism-dark",
            "scandi-light",
            { "name": "brand-serif", "tokens": { "colors": { "primary": "#111111" } } }
        ]))
        .unwrap(),
    );
    let (importer, artifacts) = split_schema(&s, schema).expect("split");
    assert_eq!(
        serde_json::to_value(&artifacts[0].schema.themes).unwrap(),
        serde_json::to_value(&importer.themes).unwrap(),
        "a lazy page runs inside the importer, which ships a stylesheet for every theme it declares"
    );
    assert!(artifacts[0].schema.themes.is_some());
}

#[test]
fn control_an_importer_without_themes_splits_without_them() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    schema.themes = None;
    let (_, artifacts) = split_schema(&s, schema).expect("split");
    assert!(artifacts[0].schema.themes.is_none());
}

#[test]
fn control_an_importer_without_egress_splits_without_one() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (_, artifacts) = split(&s).expect("split");
    assert_eq!(artifacts[0].schema.egress, None);
}

#[test]
fn the_split_moves_the_lazy_orbitals_ledger_rows_to_its_own_schema() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (schema, artifacts) = split(&s).expect("split");
    let ledger = schema.ledger.as_ref().expect("the importer keeps a ledger");
    let child = artifacts[0].schema.ledger.as_ref().expect("the lazy program carries its rows");
    let blog_id = artifacts[0].schema.orbitals[0].id.clone().expect("a stamped orbital");
    let home_id = schema.orbitals[0].id.clone().expect("a stamped orbital");
    assert!(child.entries.contains_key(&blog_id) && !ledger.entries.contains_key(&blog_id), "the moved orbital's row moves");
    assert!(ledger.entries.contains_key(&home_id) && !child.entries.contains_key(&home_id), "control: the importer keeps its own");
    assert!(
        child.entries.values().all(|e| e.id == blog_id || e.parent.is_some()),
        "every other row the lazy program carries hangs under its orbital"
    );
    assert!(ledger.entries.values().all(|e| e.parent.as_deref() != Some(blog_id.as_str())), "no row under the moved orbital stays behind");
}

#[test]
fn a_schema_compiled_from_elsewhere_resolves_imports_against_its_source() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let elsewhere = tempfile::TempDir::new().unwrap();
    let lowered = elsewhere.path().join("lowered.orb");
    std::fs::copy(&s.path, &lowered).unwrap();
    let oir = orbital_compiler::phases::compile_file_with_source(
        &lowered,
        &s.path,
        &CompilerOptions::default(),
    )
    .expect("imports resolve beside the source, not beside the lowered copy");
    assert_eq!(oir.pages.len(), 2);
}

#[test]
fn control_compile_file_resolves_against_its_own_path() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let elsewhere = tempfile::TempDir::new().unwrap();
    let lowered = elsewhere.path().join("lowered.orb");
    std::fs::copy(&s.path, &lowered).unwrap();
    assert!(orbital_compiler::phases::compile_file(&lowered, &CompilerOptions::default()).is_err());
}

#[test]
fn a_program_with_locales_records_where_each_loaded_behavior_lives() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    schema.locales = Some(vec![orbital_core_base::schema::NonEmptyText::lit("en"), orbital_core_base::schema::NonEmptyText::lit("ar")]);
    inline_schema(&mut schema, &InlineConfig::default(), Some(&s.path)).expect("inline");
    let sources = schema
        .metadata
        .and_then(|m| m.message_sources)
        .expect("message sources");
    assert_eq!(
        sources.get("site").map(String::as_str),
        Some("."),
        "the program itself"
    );
    assert_eq!(
        sources.get("post").map(String::as_str),
        Some("."),
        "an imported behavior, relative to the program"
    );
}

#[test]
fn g_orb_616_a_program_that_declares_locales_keeps_its_own_and_a_bare_one_takes_its_behaviors() {
    let post = POST.replacen(r#""version": "1.0.0","#, r#""version": "1.0.0", "locales": ["en", "sl"],"#, 1);
    let s = site_with(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], Some(&post));
    let mut schema = parse_file(&s.path).unwrap();
    schema.locales = Some(vec![orbital_core_base::schema::NonEmptyText::lit("en"), orbital_core_base::schema::NonEmptyText::lit("ar")]);
    inline_schema(&mut schema, &InlineConfig::default(), Some(&s.path)).expect("inline");
    assert_eq!(schema.locales, Some(vec![orbital_core_base::schema::NonEmptyText::lit("en"), orbital_core_base::schema::NonEmptyText::lit("ar")]), "the app's declared locales are the program's (owner 2026-12-01)");

    let mut bare = parse_file(&s.path).unwrap();
    inline_schema(&mut bare, &InlineConfig::default(), Some(&s.path)).expect("inline");
    assert_eq!(bare.locales, Some(vec![orbital_core_base::schema::NonEmptyText::lit("en"), orbital_core_base::schema::NonEmptyText::lit("sl")]), "a locale-less root takes the atom's");
    assert!(bare.metadata.and_then(|m| m.message_sources).is_some());
}

#[test]
fn control_a_program_without_locales_records_no_message_sources() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    inline_schema(&mut schema, &InlineConfig::default(), Some(&s.path)).expect("inline");
    assert!(schema.metadata.and_then(|m| m.message_sources).is_none());
}

#[test]
fn the_importer_records_what_the_kernel_stub_needs_of_a_lazy_orbital() {
    let post = POST.replace(
        r#""linkedEntity": "PostState","#,
        r#""linkedEntity": "PostState", "listens": [ { "event": "PING", "triggers": "PONG" } ], "ticks": [ { "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] } ],"#,
    );
    let s = site_with(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], Some(&post));
    let (schema, _) = split(&s).expect("split");
    let page = &schema.lazy_pages.as_ref().expect("lazy pages")[0];
    let recorded = &page.traits[0];
    assert_eq!(recorded.name, "BlogWhyPostView");
    assert_eq!(recorded.listens.len(), 1);
    assert_eq!(recorded.listens[0].event, "PING");
    assert_eq!(recorded.listens[0].triggers.as_deref(), Some("PONG"));
    assert!(recorded.background_ticks);
    assert!(page.protocol.is_none(), "a route page records no protocol");

    let plain = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (schema, _) = split(&plain).expect("split");
    let control = &schema.lazy_pages.as_ref().expect("lazy pages")[0].traits[0];
    assert!(control.listens.is_empty() && !control.background_ticks, "control: a trait that listens to nothing and never ticks records neither");
}

#[test]
fn the_importer_records_a_lazy_traits_declared_dispatch_mode_and_where_the_orbital_sat() {
    let client = POST.replace(r#""linkedEntity": "PostState","#, r#""linkedEntity": "PostState", "dispatch": "client","#);
    let s = site_with(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], Some(&client));
    let (schema, _) = split(&s).expect("split");
    let page = &schema.lazy_pages.as_ref().expect("lazy pages")[0];
    assert_eq!(page.traits[0].dispatch_mode, DispatchMode::HybridClientOnly);
    assert_eq!(page.after.as_deref(), Some("Home"), "the lazy orbital followed Home");
    assert_eq!(page.places, ["BlogWhyPostView"]);

    let plain = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (schema, _) = split(&plain).expect("split");
    assert_eq!(schema.lazy_pages.as_ref().unwrap()[0].traits[0].dispatch_mode, DispatchMode::PersistedAwaited, "control: an undeclared trait awaits the server");

    let first = site(&[blog(LAZY_USE, REMAP), home(LAZY_USE, "")], true);
    let (schema, _) = split(&first).expect("split");
    assert_eq!(schema.lazy_pages.as_ref().unwrap()[0].after, None, "control: a lazy orbital that came first follows nothing");
}

/// The lazy page's `PostView` renders `@trait.HomeView` of the eager orbital, which renders `@trait.HomeLeaf`.
#[test]
fn a_lazy_stub_carries_the_pages_access_its_listed_traits_and_each_traits_embeds() {
    let embed = |children: &str| format!(r#""type": "stack", "children": [{children}]"#);
    let post = POST.replace(r#""type": "typography", "content": "Why we started""#, &embed(r#""@trait.HomeView", "@trait.HomeLeaf""#));
    let leaf = r#", { "name": "HomeLeaf", "linkedEntity": "HomeState", "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [], "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "Leaf" }] ] } ] } }"#;
    let main = home(LAZY_USE, leaf).replace(r#""type": "typography", "content": "Home""#, &embed(r#""@trait.HomeLeaf""#));
    let post = post.replace(r#""path": "/post", "#, r#""path": "/post", "access": "authenticated", "#);
    let s = site_with(&[main, blog(LAZY_USE, REMAP)], Some(&post));
    let (schema, _) = split(&s).expect("split");
    let page = &schema.lazy_pages.as_ref().expect("lazy pages")[0];
    assert_eq!(page.access, Some(orbital_core_base::schema::types::PageAccess::Authenticated));
    assert_eq!(page.places, ["BlogWhyPostView"]);
    assert_eq!(page.traits[0].embeds, ["HomeView", "HomeLeaf"]);
}

#[test]
fn a_lazy_child_carries_the_atom_header_grants_on_its_orbital_and_the_importer_does_not() {
    let net = r#""osGrants": { "net": [ { "target": "api.stripe.com:443", "kinds": ["tcp"] } ] },"#;
    let post = POST
        .replacen(r#""version": "1.0.0","#, &format!(r#""version": "1.0.0", {net}"#), 1)
        .replacen(r#""effects": [ ["render-ui""#, r#""effects": [ ["os/tcp-connect", "api.stripe.com", 443], ["render-ui""#, 1);
    let s = site_with(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], Some(&post));
    let (schema, lazy) = split(&s).expect("split");
    let child = &lazy[0].schema;
    let granted = child.orbitals[0].os_grants.as_ref().expect("the lazy orbital carries the grant");
    assert!(granted.net_allows("api.stripe.com", 443, orbital_core_base::os_grants::NetKind::Tcp));
    assert!(child.os_grants.is_none(), "{:?}", child.os_grants);
    assert!(schema.os_grants.is_none() && schema.orbitals[0].os_grants.is_none());
}

#[test]
fn control_a_lazy_atom_without_header_grants_leaves_its_orbital_without_any() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (_, lazy) = split(&s).expect("split");
    assert!(lazy[0].schema.orbitals[0].os_grants.is_none());
}

fn kept_name_page(orbital: &str, alias: &str) -> String {
    format!(
        r#"{{ "name": "{orbital}", "uses": [ {{ "from": "./{orbital}.orb", "as": "{alias}", "lazy": true }} ], "entity": "{alias}.orbitals.{orbital}.entity", "traits": [], "reference": {{ "ref": "{alias}.orbitals.{orbital}" }} }}"#
    )
}

fn upstream_with_screen(orbital: &str, path: &str) -> String {
    format!(
        r#"{{ "name": "{orbital}", "version": "1.0.0", "orbitals": [ {{
      "name": "{orbital}",
      "expects": [ {{ "kind": "state", "traitName": "Body", "state": "idle" }} ],
      "entity": {{ "name": "{orbital}State", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
      "traits": [
        {{ "name": "Body", "linkedEntity": "{orbital}State", "stateMachine": {{ "states": [ {{ "name": "idle", "isInitial": true }} ], "events": [],
          "transitions": [ {{ "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", {{ "type": "typography", "content": "{orbital}" }}] ] }} ] }} }},
        {{ "name": "Screen", "linkedEntity": "{orbital}State", "stateMachine": {{ "states": [ {{ "name": "idle", "isInitial": true }} ], "events": [],
          "transitions": [ {{ "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", {{ "type": "stack", "children": ["@trait.Body"] }}] ] }} ] }} }}
      ],
      "pages": [ {{ "name": "{orbital}Page", "path": "{path}", "traits": [ {{ "ref": "Screen" }} ] }} ]
    }} ] }}"#
    )
}

fn two_kept_name_pages() -> Site {
    let s = site_with(&[home("", ""), kept_name_page("IntroEN", "En"), kept_name_page("IntroAR", "Ar")], None);
    let dir = s.path.parent().unwrap();
    std::fs::write(dir.join("IntroEN.orb"), upstream_with_screen("IntroEN", "/docs/intro")).unwrap();
    std::fs::write(dir.join("IntroAR.orb"), upstream_with_screen("IntroAR", "/ar/docs/intro")).unwrap();
    s
}

fn lazy_trait_names(child: &orbital_compiler::phases::lazy::ResolvedLazy) -> Vec<String> {
    child
        .schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter())
        .filter_map(|t| t.trait_name().map(str::to_string))
        .collect()
}

#[test]
fn two_lazy_pages_that_keep_their_upstream_name_get_app_unique_trait_names() {
    let s = two_kept_name_pages();
    let (schema, lazy) = split(&s).expect("split");
    let names: Vec<Vec<String>> = lazy.iter().map(lazy_trait_names).collect();
    assert_eq!(names, vec![vec!["IntroENBody".to_string(), "IntroENScreen".to_string()], vec!["IntroARBody".to_string(), "IntroARScreen".to_string()]]);
    let places: Vec<Vec<String>> = schema.lazy_pages.iter().flatten().map(|p| p.places.iter().map(|t| t.to_string()).collect()).collect();
    assert_eq!(places, vec![vec!["IntroENScreen".to_string()], vec!["IntroARScreen".to_string()]]);
    let screen_embeds: Vec<String> = schema.lazy_pages.iter().flatten().flat_map(|p| p.traits.iter().flat_map(|t| t.embeds.iter().map(|e| e.to_string()))).collect();
    assert_eq!(screen_embeds, ["IntroENBody", "IntroARBody"], "the stub's embeds follow the rename");
    let embeds = serde_json::to_string(&lazy[0].schema).unwrap();
    assert!(embeds.contains("@trait.IntroENBody"), "the page's own @trait embed follows the rename: {embeds}");
    assert!(!embeds.contains("\"@trait.Body\""), "no embed is left on the old name");
    assert!(embeds.contains("\"traitName\":\"IntroENBody\""), "the orbital's expects follow the rename: {embeds}");
}

#[test]
fn control_a_lazy_page_imported_under_a_new_name_is_prefixed_once() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let (_, lazy) = split(&s).expect("split");
    assert_eq!(lazy_trait_names(&lazy[0]), vec!["BlogWhyPostView".to_string()]);
}

/// A program with no `uses lazy` compiles to the same IR from its split resolve as from its file, so `generate`
/// resolves it once (P-049: the launchpad's start resolved its 45.8 MB program twice).
#[test]
fn a_program_without_lazy_imports_compiles_to_the_same_ir_from_its_split_resolve() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let options = CompilerOptions::default();
    let direct = orbital_compiler::phases::compile_file_with_source(&s.path, &s.path, &options).expect("compiles from the file");
    let (resolved, lazy, _) = orbital_compiler::phases::lazy::resolve_program_with_path(parse_file(&s.path).expect("parses"), &options, Some(&s.path))
        .expect("resolves");
    assert!(lazy.is_empty());
    let reused = orbital_compiler::phases::compile_schema_with_path(resolved, &options, Some(&s.path)).expect("compiles from the resolve");
    let content = |oir: &orbital_core_base::ir::OirModule| {
        let mut v = serde_json::to_value(oir).unwrap();
        v["metadata"].as_object_mut().expect("metadata").remove("generatedAt");
        v
    };
    let (direct, reused) = (content(&direct), content(&reused));
    assert!(direct == reused, "first difference at {}", first_difference(&direct, &reused, String::new()).unwrap_or_default());
}

fn first_difference(a: &serde_json::Value, b: &serde_json::Value, at: String) -> Option<String> {
    match (a, b) {
        (serde_json::Value::Object(x), serde_json::Value::Object(y)) => x
            .keys()
            .chain(y.keys())
            .find_map(|k| match (x.get(k), y.get(k)) {
                (Some(l), Some(r)) => first_difference(l, r, format!("{at}.{k}")),
                (l, r) => Some(format!("{at}.{k}: {} vs {}", l.map_or("absent".into(), |v| v.to_string()), r.map_or("absent".into(), |v| v.to_string()))),
            }),
        (serde_json::Value::Array(x), serde_json::Value::Array(y)) if x.len() == y.len() => {
            x.iter().zip(y).enumerate().find_map(|(i, (l, r))| first_difference(l, r, format!("{at}[{i}]")))
        }
        _ if a == b => None,
        _ => Some(format!("{at}: {a} vs {b}")),
    }
}

/// A program with no `uses lazy` resolves to the same program in its compiled form (what a served shell embeds) as
/// in its split form, so a serve resolves it once for both (P-049).
#[test]
fn a_program_without_lazy_imports_resolves_the_same_in_its_compiled_and_split_forms() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let options = CompilerOptions::default();
    let compiled = orbital_compiler::phases::resolve_compiled_program_with_path(parse_file(&s.path).expect("parses"), &options, Some(&s.path))
        .expect("resolves compiled");
    let (mut split, lazy, _) = orbital_compiler::phases::lazy::resolve_program_with_path(parse_file(&s.path).expect("parses"), &options, Some(&s.path))
        .expect("resolves split");
    assert!(lazy.is_empty());
    orbital_core_eval::link::normalize_fn_shapes(&mut split);
    let (compiled, split) = (serde_json::to_value(&compiled).unwrap(), serde_json::to_value(&split).unwrap());
    assert!(compiled == split, "first difference at {}", first_difference(&compiled, &split, String::new()).unwrap_or_default());
}

/// The program's `formatLocale` (the region whose date, time and number rules it follows) is the root's own: it
/// survives inlining its imports, and a lazy page's program carries it like the locales.
#[test]
fn the_roots_format_locale_survives_inlining_and_an_import_never_sets_it() {
    let post = POST.replacen(r#""version": "1.0.0","#, r#""version": "1.0.0", "formatLocale": "en-US","#, 1);
    let s = site_with(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], Some(&post));
    let mut schema = parse_file(&s.path).unwrap();
    schema.format_locale = Some("sl-SI".into());
    inline_schema(&mut schema, &InlineConfig::default(), Some(&s.path)).expect("inline");
    assert_eq!(schema.format_locale.as_deref(), Some("sl-SI"));

    let mut bare = parse_file(&s.path).unwrap();
    inline_schema(&mut bare, &InlineConfig::default(), Some(&s.path)).expect("inline");
    assert_eq!(bare.format_locale, None, "control: an imported behavior's formatLocale is not the program's");
}

#[test]
fn a_lazy_pages_program_carries_the_roots_format_locale() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    schema.format_locale = Some("sl-SI".into());
    let (_, lazy) = split_schema(&s, schema).expect("split");
    assert!(!lazy.is_empty());
    assert!(lazy.iter().all(|l| l.schema.format_locale.as_deref() == Some("sl-SI")));
}

#[test]
fn a_lazy_pages_program_carries_the_roots_currency() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let mut schema = parse_file(&s.path).unwrap();
    schema.currency = Some("EUR".into());
    let (_, lazy) = split_schema(&s, schema).expect("split");
    assert!(!lazy.is_empty());
    assert!(lazy.iter().all(|l| l.schema.currency.as_deref() == Some("EUR")));
}

fn validate_site(s: &Site) -> Vec<String> {
    validate_site_with(s, &[])
}

fn validate_site_with(s: &Site, program_findings: &[orbital_compiler::phases::validation::report::ProgramFinding]) -> Vec<String> {
    use orbital_compiler::phases::validation::report::{validate_parsed, ValidationInput};
    let schema = parse_file(&s.path).expect("site parses");
    let report = validate_parsed(
        ValidationInput {
            schema,
            resources_beside: None,
            locator: None,
            language: orbital_compiler::phases::validation::SchemaLanguage::English,
            path: &s.path,
            extra_patterns: None,
            service_registry: orbital_compiler::embedded::baked_service_registry().clone(),
            program_findings,
        },
        &CompilerOptions::from_env(),
    );
    report.errors.iter().map(|f| format!("{} {} {}", f.code, f.path, f.message)).collect()
}

const MOUNT_HOME_VIEW: &str = r#", "pages": { "/post": "/blog/why" }, "mounts": { "/post": ["PostView", "HomeView"] }"#;
const MOUNT_NOWHERE: &str = r#", "pages": { "/post": "/blog/why" }, "mounts": { "/post": ["PostView", "Nowhere"] }"#;

#[test]
fn a_lazy_page_may_place_a_trait_of_the_program_it_joins_exec_load_2() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, MOUNT_HOME_VIEW)], true);
    let errors = validate_site(&s);
    assert!(
        errors.iter().all(|e| !e.contains("HomeView")),
        "the root's HomeView is placeable on the lazy page: {errors:?}"
    );
}

#[test]
fn control_a_lazy_page_placing_a_trait_no_program_declares_is_still_refused() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, MOUNT_NOWHERE)], true);
    let errors = validate_site(&s);
    assert!(
        errors.iter().any(|e| e.contains("Nowhere")),
        "{errors:?}"
    );
}

fn eager_reference() -> String {
    r#"{
      "name": "BlogEager",
      "uses": [ { "from": "./post.orb", "as": "Eager" } ],
      "entity": "Eager.orbitals.Post.entity",
      "traits": [],
      "reference": { "ref": "Eager.orbitals.Post" }
    }"#
    .to_string()
}

fn program_reference_paths(site: &Site) -> Vec<(String, String)> {
    let session = orbital_compiler::phases::inline::InlineSession::default();
    session.collect_references();
    let mut options = CompilerOptions::default();
    options.inline = InlineConfig { session: Some(session.clone()), ..InlineConfig::default() };
    let schema = parse_file(&site.path).expect("site parses");
    orbital_compiler::phases::lazy::resolve_program_with_path(schema, &options, Some(&site.path)).expect("resolves");
    let root = std::fs::canonicalize(site.path.parent().unwrap()).unwrap();
    session
        .take_reference_answer(&root)
        .references
        .iter()
        .map(|r| {
            let r = serde_json::to_value(r).unwrap();
            (r["kind"].as_str().unwrap().to_string(), r["path"].as_str().unwrap().to_string())
        })
        .collect()
}

#[test]
fn a_reference_of_a_program_with_lazy_orbitals_is_addressed_by_the_index_the_program_was_written_with() {
    let s = site(&[blog(LAZY_USE, REMAP), eager_reference()], true);
    let pair = |kind: &str, path: &str| (kind.to_string(), path.to_string());
    assert_eq!(
        program_reference_paths(&s),
        [pair("uses", "orbitals[0]"), pair("orbital", "orbitals[0]"), pair("uses", "orbitals[1]"), pair("orbital", "orbitals[1]")],
        "a lazy orbital resolves with its program (G-CROSS-732), so each orbital's references keep the index it was written at"
    );
}

#[test]
fn control_a_reference_of_a_program_without_lazy_orbitals_keeps_its_index() {
    let s = site(&[eager_reference()], true);
    let pair = |kind: &str, path: &str| (kind.to_string(), path.to_string());
    assert_eq!(program_reference_paths(&s), [pair("uses", "orbitals[0]"), pair("orbital", "orbitals[0]")]);
}

#[test]
fn an_imported_program_resolves_its_own_lazy_references_when_a_composer_takes_one_of_its_orbitals() {
    let s = site(&[home(LAZY_USE, ""), blog(LAZY_USE, REMAP)], true);
    let dev = s.path.with_file_name("dev.orb");
    std::fs::write(
        &dev,
        r#"{ "name": "dev", "version": "1.0.0", "orbitals": [
          { "name": "DevWhy", "uses": [ { "from": "./site.orb", "as": "Site" } ], "entity": "Site.orbitals.BlogWhy.entity", "traits": [], "reference": { "ref": "Site.orbitals.BlogWhy", "pages": { "/blog/why": "/blog/why" } } }
        ] }"#,
    )
    .expect("write dev");
    let parsed = parse_file(&dev).expect("dev parses");
    let (schema, lazy, _) = resolve_program_with_path(parsed, &CompilerOptions::default(), Some(&dev)).expect("resolves");
    assert!(lazy.is_empty(), "the composer's own uses are eager, so nothing splits off");
    assert!(serde_json::to_string(&schema).unwrap().contains("Why we started"));
    let pages: Vec<&str> = schema
        .orbitals
        .iter()
        .flat_map(|o| o.pages.iter().flatten())
        .filter_map(|p| match p {
            PageRef::Inline(def) => Some(def.path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(pages, vec!["/blog/why"], "{:#?}", schema.orbitals.iter().map(|o| (&o.name, &o.pages)).collect::<Vec<_>>());
}

#[test]
fn control_an_eager_two_level_import_carries_the_pages() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, REMAP)], true);
    let dev = s.path.with_file_name("dev.orb");
    std::fs::write(
        &dev,
        r#"{ "name": "dev", "version": "1.0.0", "orbitals": [
          { "name": "DevWhy", "uses": [ { "from": "./site.orb", "as": "Site" } ], "entity": "Site.orbitals.BlogWhy.entity", "traits": [], "reference": { "ref": "Site.orbitals.BlogWhy", "pages": { "/blog/why": "/blog/why" } } }
        ] }"#,
    )
    .expect("write dev");
    let parsed = parse_file(&dev).expect("dev parses");
    let (schema, lazy, _) = resolve_program_with_path(parsed, &CompilerOptions::default(), Some(&dev)).expect("resolves");
    assert!(lazy.is_empty());
    assert!(serde_json::to_string(&schema).unwrap().contains("Why we started"));
    let pages: Vec<&str> = schema
        .orbitals
        .iter()
        .flat_map(|o| o.pages.iter().flatten())
        .filter_map(|p| match p {
            PageRef::Inline(def) => Some(def.path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(pages, vec!["/blog/why"], "{:#?}", schema.orbitals.iter().map(|o| (&o.name, &o.pages)).collect::<Vec<_>>());
}

fn unknown_ref_finding() -> orbital_compiler::phases::validation::report::ProgramFinding {
    use orbital_compiler::phases::validation::report::{FindingSeverity, ProgramFinding};
    ProgramFinding {
        code: "ORB_ID_UNKNOWN_REF".into(),
        path: "orbitals[0 (Blog)].traits[0].entityRefIds[Person]".into(),
        message: "id matches no arena node nor ledger entry".into(),
        suggestion: String::new(),
        severity: FindingSeverity::Error,
        valid_values: None,
        entity: None,
        field: None,
    }
}

#[test]
fn an_unknown_id_ref_does_not_hide_the_compile_checks_of_the_program_g_orbital_core_325() {
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, MOUNT_NOWHERE)], true);
    let errors = validate_site_with(&s, &[unknown_ref_finding()]);
    assert!(errors.iter().any(|e| e.starts_with("ORB_ID_UNKNOWN_REF")), "the ref finding is still reported: {errors:?}");
    assert!(errors.iter().any(|e| e.contains("Nowhere") && !e.contains("lazy[")), "the deeper check still runs: {errors:?}");
}

#[test]
fn control_another_program_error_still_stops_the_compile_g_orbital_core_325() {
    use orbital_compiler::phases::validation::report::ProgramFinding;
    let s = site(&[home(EAGER_USE, ""), blog(EAGER_USE, MOUNT_NOWHERE)], true);
    let other = ProgramFinding { code: "LINT_OTHER".into(), ..unknown_ref_finding() };
    let errors = validate_site_with(&s, &[other]);
    assert!(errors.iter().all(|e| !e.contains("Nowhere")), "another lint error still stops the compile: {errors:?}");
}

const POST_EXPECTING_AUTHOR: &str = r#"{
  "name": "post",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Post",
      "expects": [ { "kind": "entity", "name": "Author", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string" } ] } ],
      "entity": { "name": "PostState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "name": "PostByline",
          "linkedEntity": "Author",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "@entity.name" }] ] }
            ]
          }
        }
      ],
      "pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostByline" } ] } ]
    }
  ]
}"#;

fn home_with_person(uses: &str) -> String {
    format!(
        r#"{{
      "name": "Home",
      "uses": [ {uses} ],
      "entity": {{ "name": "Person", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }}, {{ "name": "name", "type": "string" }} ] }},
      "traits": [
        {{
          "name": "HomeView",
          "linkedEntity": "Person",
          "stateMachine": {{
            "states": [ {{ "name": "idle", "isInitial": true }} ],
            "events": [],
            "transitions": [ {{ "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", {{ "type": "typography", "content": "Home" }}] ] }} ]
          }}
        }}
      ],
      "pages": [ {{ "name": "HomePage", "path": "/", "traits": [ {{ "ref": "HomeView" }} ] }} ]
    }}"#
    )
}

fn blog_binding_author(uses: &str) -> String {
    format!(
        r#"{{
      "name": "BlogWhy",
      "uses": [ {uses} ],
      "entity": "Why.orbitals.Post.entity",
      "traits": [],
      "reference": {{ "ref": "Why.orbitals.Post", "pages": {{ "/post": "/blog/why" }}, "entities": {{ "Author": "Person" }} }}
    }}"#
    )
}

#[test]
fn g_cross_732_a_lazy_behavior_binds_an_entity_only_its_importer_declares() {
    let s = site_with(&[home_with_person(LAZY_USE), blog_binding_author(LAZY_USE)], Some(POST_EXPECTING_AUTHOR));
    let (schema, lazy) = split(&s).expect("a lazy behavior may name its importer's entities");
    assert_eq!(schema.orbitals.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["Home"]);
    assert_eq!(schema.lazy_pages.iter().flatten().map(|p| p.path.as_str()).collect::<Vec<_>>(), vec!["/blog/why"]);
    assert_eq!(lazy.len(), 1);
    let child = &lazy[0].schema;
    assert_eq!(child.orbitals.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["BlogWhy"]);
    let linked: Vec<_> = child.orbitals[0]
        .traits
        .iter()
        .filter_map(|t| match t {
            orbital_core_base::schema::TraitReference::Inline(def) => def.linked_entity.clone(),
            _ => None,
        })
        .collect();
    assert!(linked.iter().any(|e| e == "Person"), "the byline reads the importer's Person: {linked:?}");
}

#[test]
fn control_g_cross_732_the_same_behavior_imported_eagerly_resolves() {
    let s = site_with(&[home_with_person(EAGER_USE), blog_binding_author(EAGER_USE)], Some(POST_EXPECTING_AUTHOR));
    let (schema, lazy) = split(&s).expect("eager import resolves");
    assert!(lazy.is_empty());
    assert_eq!(schema.orbitals.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["Home", "BlogWhy"]);
}

#[test]
fn g_cross_732_an_eager_trait_reading_an_entity_only_a_lazy_orbital_declares_is_refused() {
    let home_reads_post = home_with_person(LAZY_USE).replace(r#""linkedEntity": "Person","#, r#""linkedEntity": "BlogWhyPostState","#);
    assert!(home_reads_post.contains(r#""linkedEntity": "BlogWhyPostState""#), "the fixture edit applied");
    let s = site_with(&[home_reads_post, blog_binding_author(LAZY_USE)], Some(POST_EXPECTING_AUTHOR));
    assert_eq!(
        inline_code(split(&s).map(|_| ()).expect_err("the entity's definition would load only with the lazy page")),
        "ORB_LAZY_EAGER_REF"
    );
}

const POLICY_POST: &str = r#"{
  "name": "post",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Post",
      "entity": {
        "name": "PostState",
        "persistence": "persistent",
        "create_policy": ["or", ["=", "@user.role", "moderator"], ["=", "@user.role", "admin"]],
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "auxiliaryEntities": [
        {
          "name": "PostUser",
          "identity": true,
          "persistence": "persistent",
          "fields": [
            { "name": "id", "type": "string", "required": true },
            { "name": "role", "type": "string", "values": ["member", "moderator", "admin"] }
          ]
        }
      ],
      "traits": [
        {
          "name": "PostView",
          "linkedEntity": "PostState",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [],
            "transitions": []
          }
        }
      ],
      "pages": [ { "name": "PostPage", "path": "/post", "traits": [ { "ref": "PostView" } ] } ]
    }
  ]
}"#;

fn policy_nodes(value: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k == "create_policy" || k == "createPolicy" {
                    out.push(v.clone());
                }
                policy_nodes(v, out);
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| policy_nodes(v, out)),
        _ => {}
    }
}

#[test]
fn a_lazy_orbital_split_out_carries_its_entity_policy_with_roles_remapped() {
    let roster = r#"{
      "name": "Roster",
      "entity": {
        "name": "Staff",
        "identity": true,
        "persistence": "persistent",
        "fields": [
          { "name": "id", "type": "string", "required": true },
          { "name": "role", "type": "string", "values": ["owner", "lead", "staff"] }
        ]
      },
      "traits": []
    }"#
    .to_string();
    let reference = blog(
        LAZY_USE,
        r#", "roles": { "admin": ["owner"], "moderator": ["lead", "owner"] }, "pages": { "/post": "/blog/why" }"#,
    );
    let s = site_with(&[home(LAZY_USE, ""), reference, roster], Some(POLICY_POST));
    let (_schema, lazy) = split(&s).expect("split");
    assert_eq!(lazy.len(), 1);
    let json = serde_json::to_value(&lazy[0].schema).expect("serializes");
    let mut policies = Vec::new();
    policy_nodes(&json, &mut policies);
    assert!(!policies.is_empty(), "the split schema carries the entity policy: {json}");
    let text = serde_json::to_string(&policies).expect("policies serialize");
    assert!(!text.contains("\"admin\"") && !text.contains("\"moderator\""), "bare upstream roles survive the split: {text}");
    assert!(text.contains("\"owner\"") && text.contains("\"lead\""), "the consumer roles are present: {text}");
}


fn blog_again_binding(uses: &str, author: &str) -> String {
    format!(
        r#"{{
      "name": "BlogAgain",
      "uses": [ {uses} ],
      "entity": "Why.orbitals.Post.entity",
      "traits": [],
      "reference": {{ "ref": "Why.orbitals.Post", "pages": {{ "/post": "/blog/again" }}, "entities": {{ "Author": "{author}" }} }}
    }}"#
    )
}

fn post_expecting_any_author() -> String {
    let post = POST_EXPECTING_AUTHOR.replace(r#", { "name": "name", "type": "string" }"#, "").replace("@entity.name", "Post");
    assert!(!post.contains("@entity.name") && !post.contains(r#""name": "name""#), "the fixture edit applied");
    post
}

#[test]
fn g_cross_732_a_lazy_trait_reading_an_entity_only_another_lazy_orbital_declares_is_refused() {
    let s = site_with(
        &[home_with_person(LAZY_USE), blog_binding_author(LAZY_USE), blog_again_binding(LAZY_USE, "BlogWhyPostState")],
        Some(&post_expecting_any_author()),
    );
    assert_eq!(
        inline_code(split(&s).map(|_| ()).expect_err("the entity's definition would load only with the other lazy page")),
        "ORB_LAZY_EAGER_REF"
    );
}

#[test]
fn control_g_cross_732_a_lazy_trait_reading_an_entity_an_eager_orbital_declares_splits() {
    let s = site_with(
        &[home_with_person(LAZY_USE), blog_binding_author(LAZY_USE), blog_again_binding(LAZY_USE, "Person")],
        Some(&post_expecting_any_author()),
    );
    let (_, lazy) = split(&s).expect("an eager orbital's entity loads with the program");
    assert_eq!(lazy.len(), 2);
}

fn about() -> String {
    r#"{
  "name": "About",
  "entity": { "name": "AboutState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
  "traits": [
    {
      "name": "AboutView",
      "linkedEntity": "AboutState",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [],
        "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "About" }] ] } ]
      }
    }
  ],
  "pages": [ { "name": "AboutPage", "path": "/about", "traits": [ { "ref": "AboutView" } ] } ]
}"#.to_string()
}

#[test]
fn split_pages_moves_every_page_after_the_first_into_a_lazy_part() {
    let s = site_with(&[home("", ""), about()], None);
    let options = CompilerOptions { split_pages: true, ..CompilerOptions::default() };
    let (schema, lazy, _) = resolve_program_with_path(parse_file(&s.path).expect("parses"), &options, Some(&s.path)).expect("resolves");
    assert_eq!(schema.orbitals.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["Home", "About"]);
    let stub = schema.orbitals.iter().find(|o| o.name == "About").expect("About's eager stub");
    assert!(stub.traits.is_empty() && stub.pages.iter().flatten().next().is_none(), "the stub holds only the entity");
    assert_eq!(lazy.len(), 1);
    assert_eq!(lazy[0].orbital, "About");
    assert!(schema.lazy_pages.as_ref().expect("lazy pages").iter().any(|p| p.path == "/about"));
}

#[test]
fn control_split_pages_off_keeps_every_page_eager() {
    let s = site_with(&[home("", ""), about()], None);
    let (schema, lazy, _) = resolve_program_with_path(parse_file(&s.path).expect("parses"), &CompilerOptions::default(), Some(&s.path)).expect("resolves");
    assert_eq!(schema.orbitals.len(), 2);
    assert!(lazy.is_empty());
    assert!(schema.lazy_pages.is_none());
}

fn boot() -> String {
    r#"{
  "name": "Boot",
  "entity": { "name": "BootState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
  "traits": [
    {
      "name": "BootView",
      "linkedEntity": "BootState",
      "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [],
        "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [] } ] }
    }
  ],
  "pages": [ { "name": "BootPage", "path": "", "protocol": "boot", "traits": [ { "ref": "BootView" } ] } ]
}"#.to_string()
}

#[test]
fn split_pages_keeps_the_first_route_page_not_a_protocol_page_eager() {
    let s = site_with(&[boot(), home("", ""), about()], None);
    let options = CompilerOptions { split_pages: true, ..CompilerOptions::default() };
    let (schema, lazy, _) = resolve_program_with_path(parse_file(&s.path).expect("parses"), &options, Some(&s.path)).expect("resolves");
    assert_eq!(schema.orbitals.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["Boot", "Home", "About"]);
    assert_eq!(lazy.len(), 1);
    assert_eq!(lazy[0].orbital, "About");
}

#[test]
fn split_pages_leaves_a_second_orbital_sharing_the_entry_path_eager() {
    let mut twin = about();
    twin = twin.replace("\"name\": \"About\"", "\"name\": \"AboutTwin\"");
    twin = twin.replace("\"/about\"", "\"/\"");
    let s = site_with(&[home("", ""), twin], None);
    let options = CompilerOptions { split_pages: true, ..CompilerOptions::default() };
    let (schema, lazy, _) = resolve_program_with_path(parse_file(&s.path).expect("parses"), &options, Some(&s.path)).expect("resolves");
    assert_eq!(schema.orbitals.len(), 2, "the tied route page stays eager");
    assert!(lazy.is_empty());
}

fn linking_trait(entity: &str) -> String {
    format!(
        r#", {{ "name": "Reader", "linkedEntity": "{entity}", "stateMachine": {{ "states": [ {{ "name": "idle", "isInitial": true }} ], "events": [], "transitions": [ {{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }} ] }} }}"#
    )
}

fn split_pages_options() -> CompilerOptions {
    CompilerOptions { split_pages: true, ..CompilerOptions::default() }
}

fn entity_count(schema: &OrbitalSchema, name: &str) -> usize {
    schema
        .orbitals
        .iter()
        .flat_map(|o| o.entity_refs())
        .filter(|e| e.as_inline().is_some_and(|d| d.name == name))
        .count()
}

#[test]
fn split_pages_keeps_a_lazy_orbitals_entity_in_an_eager_stub_of_its_orbital() {
    let s = site_with(&[home("", &linking_trait("AboutState")), about()], None);
    let (schema, lazy, _) =
        resolve_program_with_path(parse_file(&s.path).expect("parses"), &split_pages_options(), Some(&s.path)).expect("resolves");
    assert_eq!(lazy.len(), 1);
    let stub = schema.orbitals.iter().find(|o| o.name == "About").expect("stub in the importer");
    assert!(stub.entity.as_inline().is_some_and(|d| d.name == "AboutState"));
    assert!(stub.traits.is_empty());
    assert!(stub.pages.iter().flatten().next().is_none());
    let part = lazy[0].schema.orbitals.iter().find(|o| o.name == "About").expect("part orbital");
    assert!(!part.traits.is_empty());
    assert!(part.pages.iter().flatten().next().is_some());
    assert!(matches!(&part.entity, orbital_core_base::schema::EntityRef::Reference(r) if r == "About.entity"));
    assert!(part.auxiliary_entities.is_none());
    let total = entity_count(&schema, "AboutState") + lazy.iter().map(|l| entity_count(&l.schema, "AboutState")).sum::<usize>();
    assert_eq!(total, 1);
    let entity_id = stub.entity.as_inline().and_then(|d| d.id.clone()).expect("a stamped entity");
    let importer = schema.ledger.as_ref().expect("the importer keeps a ledger");
    let part_ledger = lazy[0].schema.ledger.as_ref().expect("the part carries its rows");
    assert!(importer.entries.contains_key(&entity_id) && !part_ledger.entries.contains_key(&entity_id), "the entity's row stays with its eager stub");
}

#[test]
fn split_pages_still_refuses_an_eager_page_mounting_a_lazy_trait() {
    let eager = home("", "").replace(r#"{ "ref": "HomeView" }"#, r#"{ "ref": "HomeView" }, { "ref": "AboutView" }"#);
    let s = site_with(&[eager, about()], None);
    let err = resolve_program_with_path(parse_file(&s.path).expect("parses"), &split_pages_options(), Some(&s.path)).map(|_| ()).expect_err("refused");
    assert_eq!(inline_code(err), "ORB_LAZY_EAGER_REF");
}

// P-086 R3: every file a program uses is prelowered, nested ones too; a failure in one still surfaces as it always did.
fn other_reference() -> String {
    r#"{
      "name": "BlogOther",
      "uses": [ { "from": "./other.orb", "as": "O" } ],
      "entity": "O.orbitals.Other.entity",
      "traits": [],
      "reference": { "ref": "O.orbitals.Other", "pages": { "/other": "/blog/other" } }
    }"#
    .to_string()
}

fn orbital_json(schema: &OrbitalSchema, name: &str) -> serde_json::Value {
    let orbital = schema.orbitals.iter().find(|o| o.name == name).expect("orbital present");
    serde_json::to_value(orbital).unwrap()
}

// Two distinct imports prelower on workers (post.orb among them); one import alone does not. The shared file's orbital is the same.
#[test]
fn a_prelowered_file_resolves_the_same_as_one_imported_alone() {
    let two = site(&[blog(EAGER_USE, REMAP), other_reference()], true);
    let dir = two.path.parent().unwrap();
    std::fs::write(dir.join("other.orb"), POST.replace("Post", "Other").replace("\"/post\"", "\"/other\"")).unwrap();
    let (with_prelower, _) = split(&two).expect("two imports resolve");
    let one = site(&[blog(EAGER_USE, REMAP)], true);
    let (alone, _) = split(&one).expect("one import resolves");
    let text = |resolved: &OrbitalSchema, s: &Site| {
        let dir = s.path.parent().unwrap();
        orbital_json(resolved, "BlogWhy").to_string().replace(dir.canonicalize().unwrap().to_str().unwrap(), "<dir>").replace(dir.to_str().unwrap(), "<dir>")
    };
    assert_eq!(text(&with_prelower, &two), text(&alone, &one));
}

fn leaf_user(name: &str) -> String {
    format!(
        r#"{{ "name": "w", "version": "1.0.0", "orbitals": [ {{ "name": "{name}", "uses": [ {{ "from": "./leaf.orb", "as": "Leaf" }} ],
      "entity": {{ "name": "{name}State", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
      "traits": [], "pages": [] }} ] }}"#
    )
}

// The importer's temp directory differs between the two sites, so it is replaced by `<dir>` in both messages; nothing else is changed.
#[test]
fn an_error_in_a_nested_import_surfaces_as_without_prelowering() {
    let message = |uses: &str| {
        let s = site(&[home(uses, "")], false);
        let dir = s.path.parent().unwrap().to_path_buf();
        std::fs::write(dir.join("a.orb"), leaf_user("AOrb")).unwrap();
        std::fs::write(dir.join("b.orb"), leaf_user("BOrb")).unwrap();
        let text = split(&s).expect_err("leaf is missing").to_string();
        let canonical = dir.canonicalize().unwrap();
        text.replace(canonical.to_str().unwrap(), "<dir>").replace(dir.to_str().unwrap(), "<dir>")
    };
    let prelowered = message(r#"{ "from": "./a.orb", "as": "A" }, { "from": "./b.orb", "as": "B" }"#);
    let alone = message(r#"{ "from": "./a.orb", "as": "A" }"#);
    assert!(prelowered.contains("leaf"), "{prelowered}");
    assert_eq!(prelowered, alone);
}
