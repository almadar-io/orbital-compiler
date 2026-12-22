//! Regression: when TWO orbitals in one app each compose the SAME source atom,
//! each auto-pulls the atom's `@trait.<Sibling>` under the sibling's original
//! name. Identical names in two orbitals collide app-wide
//! (`ORB_T_DUPLICATE_NAME`). The inline phase uniquifies the colliding pulled
//! siblings — prefixing with the owning orbital name — and rewrites both the
//! pulling trait's `@trait.<old>` render literal AND its `listens` source so the
//! sibling stays referenced. Single-use pulls keep their clean source name.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{ListenSource, TraitReference};

const ATOM: &str = r#"{
  "name": "test-checkin-atom",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "CheckinOrbital",
      "entity": {
        "name": "Checkin",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "traits": [
        {
          "name": "CheckinScan",
          "linkedEntity": "Checkin",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "VERIFY" } ],
            "transitions": [
              {
                "from": "idle",
                "to": "idle",
                "event": "VERIFY",
                "effects": [
                  ["render-ui", "main", {
                    "type": "stack",
                    "children": [ "@trait.CheckinStepper" ]
                  }]
                ]
              }
            ]
          },
          "listens": [
            { "event": "ADVANCE", "triggers": "VERIFY", "source": { "kind": "trait", "trait": "CheckinStepper" } }
          ]
        },
        {
          "name": "CheckinStepper",
          "linkedEntity": "Checkin",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "ADVANCE" } ],
            "transitions": [
              {
                "from": "idle",
                "to": "idle",
                "event": "ADVANCE",
                "effects": [
                  ["render-ui", "main", { "type": "stepper" }]
                ]
              }
            ]
          },
          "emits": [ { "event": "ADVANCE" } ]
        }
      ],
      "pages": [
        { "name": "CheckinPage", "path": "/checkin", "traits": [ { "ref": "CheckinScan" }, { "ref": "CheckinStepper" } ] }
      ]
    }
  ]
}"#;

const CONSUMER: &str = r#"{
  "name": "test-checkin-consumer",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "TechnicianOrbital",
      "uses": [ { "from": "./atom.orb", "as": "Checkin" } ],
      "entity": {
        "name": "Technician",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "traits": [
        { "ref": "Checkin.traits.CheckinScan", "linkedEntity": "Technician", "name": "TechnicianFieldCheckin" }
      ],
      "pages": [
        { "name": "TechPage", "path": "/tech", "traits": [ { "ref": "TechnicianFieldCheckin" } ] }
      ]
    },
    {
      "name": "JobCheckinOrbital",
      "uses": [ { "from": "./atom.orb", "as": "Checkin" } ],
      "entity": {
        "name": "Job",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "traits": [
        { "ref": "Checkin.traits.CheckinScan", "linkedEntity": "Job", "name": "JobArrivalCheckin" }
      ],
      "pages": [
        { "name": "JobPage", "path": "/job", "traits": [ { "ref": "JobArrivalCheckin" } ] }
      ]
    }
  ]
}"#;

fn orbital_trait_names(schema: &orbital_core_base::schema::OrbitalSchema, idx: usize) -> Vec<String> {
    schema.orbitals[idx]
        .traits
        .iter()
        .filter_map(|t| match t {
            TraitReference::Inline(td) => Some(td.name.clone()),
            other => other.trait_name().map(|s| s.to_string()),
        })
        .collect()
}

#[test]
fn cross_orbital_pulled_siblings_are_uniquified() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), ATOM).expect("write atom");
    let consumer_path = dir.path().join("consumer.orb");
    std::fs::write(&consumer_path, CONSUMER).expect("write consumer");

    let mut schema = parse_file(&consumer_path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer_path))
        .expect("inline succeeds");

    let tech_names = orbital_trait_names(&schema, 0);
    let job_names = orbital_trait_names(&schema, 1);

    // Each orbital pulled its own stepper sibling, uniquified by orbital name.
    assert!(
        tech_names
            .iter()
            .any(|n| n == "TechnicianOrbitalCheckinStepper"),
        "TechnicianOrbital should carry a uniquified stepper; got {tech_names:?}"
    );
    assert!(
        job_names
            .iter()
            .any(|n| n == "JobCheckinOrbitalCheckinStepper"),
        "JobCheckinOrbital should carry a uniquified stepper; got {job_names:?}"
    );

    // The bare colliding name must NOT survive in either orbital.
    assert!(
        !tech_names.iter().any(|n| n == "CheckinStepper"),
        "bare CheckinStepper must be renamed in TechnicianOrbital; got {tech_names:?}"
    );
    assert!(
        !job_names.iter().any(|n| n == "CheckinStepper"),
        "bare CheckinStepper must be renamed in JobCheckinOrbital; got {job_names:?}"
    );

    // App-wide trait names are now unique (no ORB_T_DUPLICATE_NAME).
    let mut all: Vec<String> = tech_names.iter().chain(job_names.iter()).cloned().collect();
    all.sort();
    let dedup_len = {
        let mut s = all.clone();
        s.dedup();
        s.len()
    };
    assert_eq!(
        all.len(),
        dedup_len,
        "trait names must be app-unique; got {all:?}"
    );

    // The pulling trait's `listens` source tracked the rename in each orbital.
    for (idx, expected_src) in [
        (0usize, "TechnicianOrbitalCheckinStepper"),
        (1usize, "JobCheckinOrbitalCheckinStepper"),
    ] {
        let parent = schema.orbitals[idx]
            .traits
            .iter()
            .find_map(|t| match t {
                TraitReference::Inline(td)
                    if td.name == "TechnicianFieldCheckin" || td.name == "JobArrivalCheckin" =>
                {
                    Some(td)
                }
                _ => None,
            })
            .expect("pulling trait present");
        let listens = parent.listens.as_ref().expect("parent has listens");
        let src = listens
            .iter()
            .find_map(|l| match l.source.as_ref() {
                Some(ListenSource::Trait { trait_name, .. }) => Some(trait_name.clone()),
                _ => None,
            })
            .expect("listen has a trait source");
        assert_eq!(
            src, expected_src,
            "orbital {idx} listen source should track the sibling rename"
        );
    }
}

/// An app that re-imports the consumer's two orbitals under their own names.
const REIMPORT: &str = r#"{
  "name": "test-checkin-reimport",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "TechnicianOrbital",
      "uses": [ { "from": "./consumer.orb", "as": "App" } ],
      "entity": "App.orbitals.TechnicianOrbital.entity",
      "traits": [],
      "reference": { "ref": "App.orbitals.TechnicianOrbital" }
    },
    {
      "name": "JobCheckinOrbital",
      "uses": [ { "from": "./consumer.orb", "as": "App" } ],
      "entity": "App.orbitals.JobCheckinOrbital.entity",
      "traits": [],
      "reference": { "ref": "App.orbitals.JobCheckinOrbital" }
    }
  ]
}"#;

#[test]
fn a_same_name_reimport_keeps_the_pulled_siblings_unique() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), ATOM).expect("write atom");
    std::fs::write(dir.path().join("consumer.orb"), CONSUMER).expect("write consumer");
    let app_path = dir.path().join("app.orb");
    std::fs::write(&app_path, REIMPORT).expect("write app");

    let mut schema = parse_file(&app_path).expect("app parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&app_path)).expect("inline succeeds");

    let tech = orbital_trait_names(&schema, 0);
    let job = orbital_trait_names(&schema, 1);
    let shared: Vec<&String> = tech.iter().filter(|n| job.contains(n)).collect();
    assert!(shared.is_empty(), "every trait name is app-unique, as in the imported program: {tech:?} / {job:?}");
}

/// A derived orbital that already carries its upstream's uniquified sibling
/// (`TechnicianOrbitalCheckinStepper`) and pulls the same sibling again through
/// a site of its own, beside another derived orbital in the same position.
const DERIVED_WITH_OWN_SITE: &str = r#"{
  "name": "test-checkin-derived-site",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "TechnicianOrbital",
      "uses": [ { "from": "./consumer.orb", "as": "App" }, { "from": "./atom.orb", "as": "Checkin" } ],
      "entity": "App.orbitals.TechnicianOrbital.entity",
      "traits": [
        { "ref": "Checkin.traits.CheckinScan", "linkedEntity": "Technician", "name": "TechnicianSecondCheckin" }
      ],
      "reference": { "ref": "App.orbitals.TechnicianOrbital" }
    },
    {
      "name": "JobCheckinOrbital",
      "uses": [ { "from": "./consumer.orb", "as": "App" }, { "from": "./atom.orb", "as": "Checkin" } ],
      "entity": "App.orbitals.JobCheckinOrbital.entity",
      "traits": [
        { "ref": "Checkin.traits.CheckinScan", "linkedEntity": "Job", "name": "JobSecondCheckin" }
      ],
      "reference": { "ref": "App.orbitals.JobCheckinOrbital" }
    }
  ]
}"#;

fn inline_app(app: &str) -> orbital_core_base::schema::OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), ATOM).expect("write atom");
    std::fs::write(dir.path().join("consumer.orb"), CONSUMER).expect("write consumer");
    let app_path = dir.path().join("app.orb");
    std::fs::write(&app_path, app).expect("write app");
    let mut schema = parse_file(&app_path).expect("app parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&app_path)).expect("inline succeeds");
    schema
}

#[test]
fn a_derived_orbital_pulling_a_sibling_its_upstream_already_uniquified_stays_app_unique() {
    let schema = inline_app(DERIVED_WITH_OWN_SITE);
    let tech = orbital_trait_names(&schema, 0);
    let job = orbital_trait_names(&schema, 1);
    let mut all: Vec<String> = tech.iter().chain(job.iter()).cloned().collect();
    all.sort();
    let mut unique = all.clone();
    unique.dedup();
    assert_eq!(all, unique, "every trait name is app-unique: {tech:?} / {job:?}");
    assert_eq!(
        tech.iter().filter(|n| n.contains("CheckinStepper")).count(),
        2,
        "the derived orbital keeps both steppers, its upstream's and its own site's: {tech:?}"
    );
}

/// Control: the derived orbital's own site is the only other puller, so no
/// second orbital shares the bare name and nothing needs renaming.
const DERIVED_ALONE: &str = r#"{
  "name": "test-checkin-derived-alone",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "TechnicianOrbital",
      "uses": [ { "from": "./consumer.orb", "as": "App" }, { "from": "./atom.orb", "as": "Checkin" } ],
      "entity": "App.orbitals.TechnicianOrbital.entity",
      "traits": [
        { "ref": "Checkin.traits.CheckinScan", "linkedEntity": "Technician", "name": "TechnicianSecondCheckin" }
      ],
      "reference": { "ref": "App.orbitals.TechnicianOrbital" }
    }
  ]
}"#;

#[test]
fn a_derived_orbitals_own_single_use_pull_keeps_its_clean_name() {
    let schema = inline_app(DERIVED_ALONE);
    let tech = orbital_trait_names(&schema, 0);
    assert!(tech.iter().any(|n| n == "CheckinStepper"), "single-use pull keeps its source name: {tech:?}");
    assert!(tech.iter().any(|n| n == "TechnicianOrbitalCheckinStepper"), "the upstream's copy is carried: {tech:?}");
}

/// Every trait of `schema` as its binding makes it, beside its orbital's name.
fn linked_traits(schema: &orbital_core_base::schema::OrbitalSchema) -> Vec<(String, std::sync::Arc<orbital_core_base::schema::TraitDefinition>)> {
    schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter().filter_map(|t| orbital_core_eval::link::linked(t)).map(|td| (o.name.clone(), td)))
        .collect()
}

/// Each trait-sourced listen names a trait of its own orbital, by name and by that trait's id; no two traits share an id.
fn assert_listens_name_their_own_sibling(schema: &orbital_core_base::schema::OrbitalSchema, expected: usize) {
    let traits = linked_traits(schema);
    let mut ids: Vec<&str> = traits.iter().filter_map(|(_, td)| td.id.as_deref()).collect();
    let declared = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), declared, "no two declarations share an id");
    let mut seen = 0;
    for (orbital, td) in &traits {
        for listen in td.listens.iter().flat_map(|l| l.iter()) {
            let Some(ListenSource::Trait { trait_name, trait_id }) = listen.source.as_ref() else { continue };
            let (_, source) = traits
                .iter()
                .find(|(o, t)| o == orbital && t.name == *trait_name)
                .unwrap_or_else(|| panic!("{orbital}.{}: no sibling {trait_name}", td.name));
            assert_eq!(trait_id.as_deref(), source.id.as_deref(), "{orbital}.{} listens to {trait_name} by its id", td.name);
            seen += 1;
        }
    }
    assert_eq!(seen, expected, "trait-sourced listens");
}

fn stamped(json: &str, ids: &[(&str, &str)]) -> String {
    ids.iter().fold(json.to_string(), |text, (name, id)| {
        let key = format!("\"name\": \"{name}\",\n          \"linkedEntity\"");
        assert!(text.contains(&key), "{name} is declared");
        text.replacen(&key, &format!("\"name\": \"{name}\", \"id\": \"{id}\",\n          \"linkedEntity\""), 1)
    })
}

/// G-CROSS-1299: a pulled sibling two orbitals share by id is renamed and re-identified in the second; the listen that
/// names it follows both, so a page never hears another page's sibling.
#[test]
fn g_cross_1299_a_listen_follows_a_pulled_siblings_new_id() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let atom = stamped(ATOM, &[("CheckinScan", "trt_SCAN"), ("CheckinStepper", "trt_STEPPER")])
        .replace(r#""trait": "CheckinStepper" }"#, r#""trait": "CheckinStepper", "traitId": "trt_STEPPER" }"#);
    std::fs::write(dir.path().join("atom.orb"), atom).expect("write atom");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, CONSUMER).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline succeeds");
    assert_listens_name_their_own_sibling(&schema, 2);
}

const PRESENCE: &str = r#"{ "name": "presence", "version": "1.0.0", "orbitals": [{
  "name": "PresenceOrbital",
  "entity": { "name": "Scene", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
  "traits": [
    { "name": "Beat", "id": "trt_ATOMBEAT", "linkedEntity": "Scene", "emits": [{ "event": "BEAT" }],
      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "BEAT" }], "transitions": [] } },
    { "name": "Model", "id": "trt_ATOMMODEL", "linkedEntity": "Scene",
      "listens": [{ "event": "BEAT", "triggers": "BEAT", "source": { "kind": "trait", "trait": "Beat", "traitId": "trt_ATOMBEAT" } }],
      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "BEAT" }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "BEAT", "effects": [] }] } }
  ] }] }"#;

fn uses_presence(name: &str, orbital: &str, from: &str, beat: &str, model: &str, prefix: &str, id: &str) -> String {
    format!(
        r#"{{ "name": "{name}", "version": "1.0.0", "orbitals": [{{
  "name": "{orbital}", "uses": [{{ "from": "./{from}.orb", "as": "Up" }}],
  "entity": {{ "name": "{orbital}Row", "persistence": "runtime", "fields": [{{ "name": "id", "type": "string", "required": true }}] }},
  "traits": [
    {{ "ref": "Up.traits.{beat}", "id": "trt_{id}BEAT", "name": "{prefix}Beat" }},
    {{ "ref": "Up.traits.{model}", "id": "trt_{id}MODEL", "name": "{prefix}Model",
       "listens": [{{ "event": "BEAT", "triggers": "BEAT", "source": {{ "kind": "trait", "trait": "{prefix}Beat", "traitId": "trt_{id}BEAT" }} }}] }}
  ] }}] }}"#
    )
}

/// G-ORBITAL-COMPILER-042: a use whose target is itself a use of another atom takes the caller's name, id and
/// provenance, whether or not the target arrives shared.
#[test]
fn g_orbital_compiler_042_a_use_of_a_shared_use_is_the_callers_own_declaration() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let write = |name: &str, text: String| std::fs::write(dir.path().join(format!("{name}.orb")), text).expect("write");
    write("presence", PRESENCE.to_string());
    write("shell", uses_presence("shell", "ShellOrbital", "presence", "Beat", "Model", "Shell", "SHELL"));
    write("page", uses_presence("page", "PageOrbital", "shell", "ShellBeat", "ShellModel", "Page", "PAGE"));
    let path = dir.path().join("page.orb");
    let mut schema = parse_file(&path).expect("page parses");
    let declared: Vec<Option<String>> = schema.orbitals[0].traits.iter().map(|t| t.trait_decl_id().map(str::to_string)).collect();
    assert!(declared.iter().all(Option::is_some), "control: the page declares its own ids: {declared:?}");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline succeeds");
    let traits = linked_traits(&schema);
    for (name, id, original) in [("PageBeat", &declared[0], "ShellBeat"), ("PageModel", &declared[1], "ShellModel")] {
        let names: Vec<&str> = traits.iter().map(|(_, td)| td.name.as_str()).collect();
        let (_, td) = traits.iter().find(|(_, td)| td.name == name).unwrap_or_else(|| panic!("{name} in {names:?}"));
        assert_eq!(&td.id, id, "{name} keeps the id its caller declared");
        let from = td.source_behavior.as_ref().expect("provenance");
        assert_eq!((from.alias.as_str(), from.original_name.as_str()), ("Up", original), "{name} comes from the atom its caller imports");
    }
    assert_listens_name_their_own_sibling(&schema, 1);
}
