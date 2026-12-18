//! Page modifiers (`access`, `indexing`, `title`, `description`) survive
//! imports: a whole-orbital `pages {}` remap keeps them, a page reference
//! inherits what it does not override, and no import may weaken an upstream
//! `access: authenticated` to `public`.

use orbital_core_base::json_value::{from_json_str};
use orbital_compiler::phases::inline::{inline_schema, InlineConfig, InlineError};
use orbital_compiler::phases::parse::parse_file;
use orbital_compiler::phases::{compile_schema, CompilerOptions};
use orbital_core_base::schema::{
    OrbitalSchema, PageAccess, PageDefinition, PageIndexing, PageMeta, PageRef, SiteMeta,
};

const UPSTREAM: &str = r#"{
  "name": "modifiers-upstream",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "AccountOrbital",
      "entity": {
        "name": "Account",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "traits": [
        {
          "name": "AccountView",
          "linkedEntity": "Account",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" } ],
            "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [] } ]
          }
        }
      ],
      "pages": [
        {
          "name": "AccountPage", "path": "/account", "traits": [ { "ref": "AccountView" } ],
          "access": "authenticated", "indexing": "noindex", "title": ["i18n/t", "up:meta.account"]
        },
        {
          "name": "AboutPage", "path": "/about", "traits": [ { "ref": "AccountView" } ],
          "access": "public", "indexing": "index", "title": "About", "description": "Who we are"
        }
      ]
    }
  ]
}"#;

fn whole_import(pages: &str) -> String {
    format!(
        r#"{{
      "name": "AccountImport",
      "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
      "entity": "Up.orbitals.AccountOrbital.entity",
      "traits": [],
      "reference": {{ "ref": "Up.orbitals.AccountOrbital", "pages": {pages} }}
    }}"#
    )
}

fn page_import(page_ref: &str) -> String {
    format!(
        r#"{{
      "name": "Local",
      "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
      "entity": "Up.entity",
      "traits": [ {{ "ref": "Up.traits.AccountView" }} ],
      "pages": [ {page_ref} ]
    }}"#
    )
}

fn consumer(orbital: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), UPSTREAM).expect("write upstream");
    let path = dir.path().join("consumer.orb");
    std::fs::write(
        &path,
        format!(r#"{{ "name": "modifiers-consumer", "version": "1.0.0", "site": {{ "origin": "https://example.org", "signIn": "/login" }}, "orbitals": [ {orbital} ] }}"#),
    )
    .expect("write consumer");
    (dir, path)
}

fn inline(orbital: &str) -> Result<OrbitalSchema, InlineError> {
    let (_dir, path) = consumer(orbital);
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path))?;
    Ok(schema)
}

fn page<'a>(schema: &'a OrbitalSchema, path: &str) -> &'a PageDefinition {
    schema
        .orbitals
        .iter()
        .flat_map(|o| o.pages.iter().flatten())
        .find_map(|p| match p {
            PageRef::Inline(p) if p.path == path => Some(p),
            _ => None,
        })
        .unwrap_or_else(|| panic!("page {path}"))
}

#[test]
fn a_pages_remap_keeps_every_modifier() {
    let schema = inline(&whole_import(
        r#"{ "/account": "/me", "/about": "/about-us" }"#,
    ))
    .expect("inline");
    let me = page(&schema, "/me");
    assert_eq!(me.access, Some(PageAccess::Authenticated));
    assert_eq!(me.indexing, Some(PageIndexing::Noindex));
    assert_eq!(me.title, Some(PageMeta::message(orbital_core_base::schema::NonEmptyText::lit("up:meta.account"))));
    let about = page(&schema, "/about-us");
    assert_eq!(
        about.description,
        Some(PageMeta::Literal("Who we are".into()))
    );
}

#[test]
fn control_an_unremapped_import_keeps_them_too() {
    let schema = inline(&whole_import("{}")).expect("inline");
    assert_eq!(
        page(&schema, "/account").access,
        Some(PageAccess::Authenticated)
    );
}

#[test]
fn a_page_reference_inherits_what_it_does_not_override() {
    let schema = inline(&page_import(
        r#"{ "ref": "Up.pages.AboutPage", "path": "/team", "indexing": "noindex" }"#,
    ))
    .expect("inline");
    let team = page(&schema, "/team");
    assert_eq!(team.indexing, Some(PageIndexing::Noindex));
    assert_eq!(team.access, Some(PageAccess::Public));
    assert_eq!(team.title, Some(PageMeta::Literal("About".into())));
}

#[test]
fn a_page_reference_may_strengthen_access() {
    let schema = inline(&page_import(
        r#"{ "ref": "Up.pages.AboutPage", "path": "/staff", "access": "authenticated" }"#,
    ))
    .expect("inline");
    assert_eq!(
        page(&schema, "/staff").access,
        Some(PageAccess::Authenticated)
    );
}

#[test]
fn a_page_reference_cannot_weaken_access() {
    let err = inline(&page_import(
        r#"{ "ref": "Up.pages.AccountPage", "path": "/open", "access": "public" }"#,
    ))
    .expect_err("weakening must fail");
    assert_eq!(err.structured_code(), "ORB_O_PAGE_ACCESS_WEAKENED");
    assert_eq!(err.structured_path(), "/open");
}

#[test]
fn the_oir_carries_page_modifiers_and_site() {
    let mut schema: OrbitalSchema = from_json_str(UPSTREAM).expect("schema");
    schema.site = Some(SiteMeta {
        origin: Some("https://example.org".into()),
        sign_in: Some("/login".into()),
        ..SiteMeta::default()
    });
    let module = compile_schema(schema, &CompilerOptions::default()).expect("compiles");
    let account = module
        .pages
        .iter()
        .find(|p| p.path == "/account")
        .expect("account page");
    assert_eq!(account.access, Some(PageAccess::Authenticated));
    assert_eq!(account.title, Some(PageMeta::message(orbital_core_base::schema::NonEmptyText::lit("up:meta.account"))));
    let site = module.site.expect("site");
    assert_eq!(site.origin.as_deref(), Some("https://example.org"));
    assert_eq!(site.sign_in.as_deref(), Some("/login"));
}

#[test]
fn control_a_page_without_modifiers_has_none_in_the_oir() {
    let schema: OrbitalSchema = from_json_str(
        &UPSTREAM
            .replace(r#""access": "authenticated", "indexing": "noindex", "title": ["i18n/t", "up:meta.account"]"#, r#""label": "Account""#),
    )
    .expect("schema");
    let module = compile_schema(schema, &CompilerOptions::default()).expect("compiles");
    let account = module
        .pages
        .iter()
        .find(|p| p.path == "/account")
        .expect("account page");
    assert_eq!((account.access, account.indexing), (None, None));
    assert!(account.title.is_none() && module.site.is_none());
}

#[test]
fn an_unsupported_metadata_expression_is_rejected_by_the_schema_type() {
    let bad = UPSTREAM.replace(
        r#""title": "About""#,
        r#""title": ["str/concat", "a", "b"]"#,
    );
    assert!(from_json_str::<OrbitalSchema>(&bad).is_err());
}

fn whole_import_with(pages: &str, modifiers: &str) -> String {
    format!(
        r#"{{
      "name": "AccountImport",
      "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
      "entity": "Up.orbitals.AccountOrbital.entity",
      "traits": [],
      "reference": {{ "ref": "Up.orbitals.AccountOrbital", "pages": {pages}, "pageModifiers": {modifiers} }}
    }}"#
    )
}

#[test]
fn a_remap_entry_declares_modifiers_over_the_upstream_page() {
    let schema = inline(&whole_import_with(
        r#"{ "/about": "/play/about" }"#,
        r#"{ "/about": { "indexing": "noindex", "title": "Play", "translationOf": "about" } }"#,
    ))
    .expect("inline");
    let about = page(&schema, "/play/about");
    assert_eq!(about.indexing, Some(PageIndexing::Noindex));
    assert_eq!(about.title, Some(PageMeta::Literal("Play".into())));
    assert_eq!(about.translation_of.as_deref(), Some("about"));
    assert_eq!(
        about.access,
        Some(PageAccess::Public),
        "absent modifiers inherit"
    );
    assert_eq!(
        about.description,
        Some(PageMeta::Literal("Who we are".into()))
    );
}

#[test]
fn control_modifiers_for_one_entry_leave_the_other_pages_alone() {
    let schema = inline(&whole_import_with(
        r#"{ "/about": "/play/about" }"#,
        r#"{ "/about": { "indexing": "noindex" } }"#,
    ))
    .expect("inline");
    assert_eq!(
        page(&schema, "/account").indexing,
        Some(PageIndexing::Noindex)
    );
    assert_eq!(
        page(&schema, "/account").access,
        Some(PageAccess::Authenticated)
    );
}

#[test]
fn a_remap_entry_cannot_weaken_access_either() {
    let err = inline(&whole_import_with(
        r#"{ "/account": "/me" }"#,
        r#"{ "/account": { "access": "public" } }"#,
    ))
    .expect_err("weakened");
    assert_eq!(err.structured_code(), "ORB_O_PAGE_ACCESS_WEAKENED");
}

#[test]
fn a_page_reference_declares_its_translation_group() {
    let schema = inline(&page_import(
        r#"{ "ref": "Up.pages.AboutPage", "path": "/ar/about", "translationOf": "about" }"#,
    ))
    .expect("inline");
    assert_eq!(
        page(&schema, "/ar/about").translation_of.as_deref(),
        Some("about")
    );
}

#[test]
fn a_pages_remap_entry_declares_the_pages_nav_entry() {
    let schema = inline(&format!(
        r#"{{
      "name": "AccountImport",
      "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
      "entity": "Up.orbitals.AccountOrbital.entity",
      "traits": [],
      "reference": {{
        "ref": "Up.orbitals.AccountOrbital",
        "pages": {{ "/account": "/me" }},
        "pageModifiers": {{ "/account": {{ "label": "My account", "icon": "user", "roles": ["owner", "manager"] }} }}
      }}
    }}"#
    ))
    .expect("inline");
    let me = page(&schema, "/me");
    assert_eq!(me.label.as_deref(), Some("My account"));
    assert_eq!(me.icon.as_deref(), Some("user"));
    assert_eq!(
        me.roles,
        Some(vec![orbital_core_base::schema::NonEmptyText::lit("owner"), orbital_core_base::schema::NonEmptyText::lit("manager")])
    );
    // control: an entry without a nav declaration leaves its page out of the nav
    assert_eq!(page(&schema, "/about").label, None);
}

#[test]
fn a_page_reference_declares_its_nav_entry() {
    let schema = inline(&page_import(
        r#"{ "ref": "Up.pages.AboutPage", "path": "/team", "label": "Team", "roles": ["staff"] }"#,
    ))
    .expect("inline");
    let team = page(&schema, "/team");
    assert_eq!(team.label.as_deref(), Some("Team"));
    assert_eq!(team.roles, Some(vec![orbital_core_base::schema::NonEmptyText::lit("staff")]));
    assert_eq!(team.icon, None);
}

const API_PAGE: &str = r#""pages": [
        { "name": "Api", "path": "", "protocol": "http",
          "address": { "host": "0.0.0.0", "port": 8080, "path": "/" },
          "traits": [ { "ref": "AccountView" } ] },"#;

fn inline_with_http_upstream(orbital: &str) -> Result<OrbitalSchema, InlineError> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), UPSTREAM.replace(r#""pages": ["#, API_PAGE))
        .expect("write upstream");
    let path = dir.path().join("consumer.orb");
    std::fs::write(
        &path,
        format!(r#"{{ "name": "modifiers-consumer", "version": "1.0.0", "orbitals": [ {orbital} ] }}"#),
    )
    .expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path))?;
    Ok(schema)
}

fn page_named<'a>(schema: &'a OrbitalSchema, name: &str) -> &'a PageDefinition {
    schema
        .orbitals
        .iter()
        .flat_map(|o| o.pages.iter().flatten())
        .find_map(|p| match p {
            PageRef::Inline(p) if p.name == name => Some(p),
            _ => None,
        })
        .unwrap_or_else(|| panic!("page {name}"))
}

fn address_of(page: &PageDefinition) -> serde_json::Value {
    serde_json::to_value(page.address.as_ref().expect("address")).expect("address json")
}

#[test]
fn a_page_reference_to_a_protocol_page_carries_its_protocol_and_address() {
    let schema = inline_with_http_upstream(&page_import(r#"{ "ref": "Up.pages.Api", "protocol": "http" }"#)).expect("inline");
    let api = page_named(&schema, "Api");
    assert_eq!(api.protocol.as_deref(), Some("http"));
    assert!(!api.is_route());
    assert_eq!(address_of(api), serde_json::json!({ "host": "0.0.0.0", "port": 8080, "path": "/" }));
}

#[test]
fn the_reference_form_overrides_the_address_and_keeps_the_protocol() {
    let schema = inline_with_http_upstream(&page_import(
        r#"{ "ref": "Up.pages.Api", "protocol": "http", "address": { "host": "127.0.0.1", "port": 9, "path": "/v1" } }"#,
    ))
    .expect("inline");
    let api = page_named(&schema, "Api");
    assert_eq!(api.protocol.as_deref(), Some("http"));
    assert_eq!(address_of(api), serde_json::json!({ "host": "127.0.0.1", "port": 9, "path": "/v1" }));
}

#[test]
fn a_page_reference_restates_its_protocol_and_it_must_match() {
    for (call_site, expected, found) in [
        (r#"{ "ref": "Up.pages.Api" }"#, "http", "route"),
        (r#"{ "ref": "Up.pages.Api", "protocol": "stdio" }"#, "http", "stdio"),
    ] {
        let err = inline_with_http_upstream(&page_import(call_site)).expect_err(call_site);
        assert_eq!(err.structured_code(), "ORB_O_PAGE_PROTOCOL_MISMATCH", "{call_site}: {err}");
        let text = err.to_string();
        assert!(text.contains(expected) && text.contains(found), "{text}");
    }
    let err = inline(&page_import(r#"{ "ref": "Up.pages.AboutPage", "protocol": "http" }"#)).expect_err("a route restated as http");
    assert_eq!(err.structured_code(), "ORB_O_PAGE_PROTOCOL_MISMATCH");
}

#[test]
fn control_a_route_reference_carries_no_protocol_or_address() {
    let schema = inline_with_http_upstream(&page_import(r#"{ "ref": "Up.pages.AboutPage" }"#)).expect("inline");
    let about = page(&schema, "/about");
    assert!(about.is_route() && about.address.is_none());
}

fn app_with_address(app_config: &str, orbital_config: &str, port: &str) -> String {
    format!(
        r#"{{ "name": "addr-app", "version": "1.0.0", {app_config}
          "orbitals": [ {{
            "name": "Local", {orbital_config}
            "entity": {{ "name": "Account", "persistence": "persistent", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
            "traits": [ {{ "name": "View", "linkedEntity": "Account",
              "stateMachine": {{ "states": [ {{ "name": "idle", "isInitial": true }} ], "events": [ {{ "key": "INIT" }} ],
                "transitions": [ {{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }} ] }} }} ],
            "pages": [ {{ "name": "Api", "path": "", "protocol": "http",
              "address": {{ "host": "0.0.0.0", "port": "{port}", "path": "/" }}, "traits": [ {{ "ref": "View" }} ] }} ]
          }} ] }}"#
    )
}

fn inline_app(source: &str) -> OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let path = dir.path().join("app.orb");
    std::fs::write(&path, source).expect("write app");
    let mut schema = parse_file(&path).expect("app parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema
}

#[test]
fn a_page_address_reading_an_app_config_knob_resolves_to_its_value() {
    let schema = inline_app(&app_with_address(
        r#""config": { "port": { "type": "number", "default": 8081 } },"#,
        "",
        "@config.port",
    ));
    assert_eq!(address_of(page_named(&schema, "Api"))["port"], serde_json::json!(8081));
}

#[test]
fn the_orbital_config_wins_over_the_app_config_for_a_page_address() {
    let schema = inline_app(&app_with_address(
        r#""config": { "port": { "type": "number", "default": 8081 } },"#,
        r#""config": { "port": { "type": "number", "default": 9090 } },"#,
        "@config.port",
    ));
    assert_eq!(address_of(page_named(&schema, "Api"))["port"], serde_json::json!(9090));
}

#[test]
fn control_a_page_address_knob_no_config_supplies_stays_a_live_read() {
    let schema = inline_app(&app_with_address("", "", "@config.port"));
    assert_eq!(address_of(page_named(&schema, "Api"))["port"], serde_json::json!("@config.port"));
}

fn inline_over_roled_upstream(reference: &str) -> OrbitalSchema {
    let upstream = UPSTREAM.replace(
        r#""access": "authenticated", "indexing": "noindex","#,
        r#""access": "authenticated", "indexing": "noindex", "label": "Account", "roles": ["approver", "viewer"],"#,
    );
    assert_ne!(upstream, UPSTREAM, "the upstream page carries nav roles");
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), upstream).expect("write upstream");
    let path = dir.path().join("consumer.orb");
    std::fs::write(
        &path,
        format!(
            r#"{{ "name": "modifiers-consumer", "version": "1.0.0", "site": {{ "origin": "https://example.org", "signIn": "/login" }}, "orbitals": [ {{
      "name": "AccountImport",
      "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
      "entity": "Up.orbitals.AccountOrbital.entity",
      "traits": [],
      "reference": {reference}
    }} ] }}"#
        ),
    )
    .expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema
}

#[test]
fn an_imports_roles_remap_carries_an_upstream_pages_nav_roles() {
    let schema = inline_over_roled_upstream(
        r#"{ "ref": "Up.orbitals.AccountOrbital", "roles": { "approver": ["owner", "manager"] } }"#,
    );
    assert_eq!(
        page(&schema, "/account").roles,
        Some(vec![orbital_core_base::schema::NonEmptyText::lit("owner"), orbital_core_base::schema::NonEmptyText::lit("manager"), orbital_core_base::schema::NonEmptyText::lit("viewer")])
    );
}

#[test]
fn control_without_a_roles_remap_the_nav_roles_stay_the_upstreams() {
    let schema = inline_over_roled_upstream(r#"{ "ref": "Up.orbitals.AccountOrbital" }"#);
    assert_eq!(
        page(&schema, "/account").roles,
        Some(vec![orbital_core_base::schema::NonEmptyText::lit("approver"), orbital_core_base::schema::NonEmptyText::lit("viewer")])
    );
}

#[test]
fn control_nav_roles_the_import_declares_itself_are_never_remapped() {
    let schema = inline_over_roled_upstream(
        r#"{ "ref": "Up.orbitals.AccountOrbital", "pages": { "/account": "/me" }, "roles": { "staff": ["owner"] }, "pageModifiers": { "/account": { "label": "Me", "roles": ["staff"] } } }"#,
    );
    assert_eq!(page(&schema, "/me").roles, Some(vec![orbital_core_base::schema::NonEmptyText::lit("staff")]));
}
