//! The validation report: one pipeline over a parsed program (lazy children, inline, enrich, comprehensive
//! validation, OIR) that yields the structured findings every renderer reads. Source positions come through
//! [`SourceLocator`], so the parser that owns the source text stays a sibling, not a dependency.

use orbital_core_base::json_value::{from_json_str};
use super::validate_comprehensive_full;
use crate::phases::inline::{
    inline_schema_with_orbital_diagnostics, InlineError, InlineSession,
};
use crate::phases::{compile_schema, enrich_schema, ExtraPatterns, SchemaLanguage};
use crate::CompilerOptions;
use orbital_core_base::ir::{OirValidator, ValidationSeverity};
use orbital_core_base::logging::ns;
use orbital_core_base::schema::{EntityRef, ExpectDeclaration, OrbitalSchema, TraitReference};
use std::path::Path;

/// A place in the source text: 1-based `line` and `col`, `len` characters long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSpan {
    pub line: u32,
    pub col: u32,
    pub len: u32,
}

/// Maps a finding's L2 path (and a failing `uses` import) back to the source the program was written in.
pub trait SourceLocator {
    /// The span for `path` and whether it is exact (`false`: the nearest tracked ancestor's).
    fn locate(&self, path: &str) -> Option<(SourceSpan, bool)>;
    /// The span of the `uses` line declaring `import`.
    fn import_span(&self, import: &str) -> Option<SourceSpan>;
}

/// [`SourceSpan`] as the 1-based range a finding reports; `approximate` when the span is the enclosing construct's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePosition {
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub approximate: bool,
}

impl SourcePosition {
    pub fn of(span: SourceSpan, exact: bool) -> Self {
        Self {
            line: span.line,
            column: span.col,
            end_line: span.line,
            end_column: span.col + span.len.max(1),
            approximate: !exact,
        }
    }
}

/// One validation finding: the one model every renderer reads.
#[derive(Debug, Clone, Default)]
pub struct Finding {
    pub code: String,
    pub path: String,
    pub message: String,
    pub suggestion: Option<String>,
    pub fix_guidance: Option<String>,
    pub expected_shape: Option<String>,
    pub valid_values: Option<Vec<String>>,
    pub position: Option<SourcePosition>,
    pub needs_install: Option<bool>,
    /// The entity the finding is about, set by the phase that raised it: for an unresolved-reference code, the
    /// entity name that did not resolve; otherwise the entity the finding sits on.
    pub entity: Option<String>,
    /// The field of `entity` the finding names, where the raising phase knows it.
    pub field: Option<String>,
}

impl Finding {
    pub fn new(code: String, path: String, message: String, suggestion: Option<String>) -> Self {
        Self { code, path, message, suggestion, ..Self::default() }
    }

    /// The human line: `[code] path: message @ line:col`, then the suggestion and the fix guidance. A finding with no
    /// code is its message alone.
    pub fn render(&self) -> String {
        if self.code.is_empty() {
            return self.message.clone();
        }
        let mut line = if self.path.is_empty() {
            format!("[{}] {}", self.code, self.message)
        } else {
            format!("[{}] {}: {}", self.code, self.path, self.message)
        };
        if let Some(position) = &self.position {
            line.push_str(&format!(" @ {}:{}", position.line, position.column));
        }
        if let Some(suggestion) = &self.suggestion {
            line.push_str(&format!(" \u{1f4a1} {suggestion}"));
        }
        if let Some(guidance) = &self.fix_guidance {
            line.push_str(&format!(" {guidance}"));
        }
        line
    }
}

/// Counts of what a validated program holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub orbitals: usize,
    pub entities: usize,
    pub traits: usize,
    pub pages: usize,
}

/// What validating one program found.
#[derive(Debug, Default)]
pub struct Report {
    pub errors: Vec<Finding>,
    pub warnings: Vec<Finding>,
    pub stats: Option<Stats>,
}

impl Report {
    /// A report whose one finding stopped validation before the program was evaluated.
    pub fn refused(finding: Finding) -> Self {
        Self { errors: vec![finding], warnings: Vec::new(), stats: None }
    }
}

/// The one pass rule: no errors, and no warnings either under the 0/0 bar.
pub fn passes(errors: usize, warnings: usize, deny_warnings: bool) -> bool {
    errors == 0 && (!deny_warnings || warnings == 0)
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingSeverity {
    Error,
    Warning,
}

/// A finding a std lint program reports for the file, placed in the report beside the compiler's.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ProgramFinding {
    pub code: String,
    pub path: String,
    pub message: String,
    #[serde(default)]
    pub suggestion: String,
    pub severity: FindingSeverity,
    /// The accepted values, when the finding names a closed set (a field type, an enum member).
    #[serde(default, rename = "validValues")]
    pub valid_values: Option<Vec<String>>,
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub field: Option<String>,
}

/// Everything the pipeline reads about one parsed program.
pub struct ValidationInput<'a> {
    pub schema: OrbitalSchema,
    /// The folder whose `locales/` and `public` dir the program is checked against; `None` skips both.
    pub resources_beside: Option<&'a Path>,
    pub locator: Option<&'a dyn SourceLocator>,
    pub language: SchemaLanguage,
    pub path: &'a Path,
    pub extra_patterns: Option<ExtraPatterns>,
    pub service_registry: crate::embedded::ServiceRegistryData,
    pub program_findings: &'a [ProgramFinding],
}

/// The finding for a failed behavior-package discovery, checked before a program is parsed: `from_env` runs discovery
/// unconditionally and an empty package list must not read as "none installed".
pub fn discovery_refusal(options: &CompilerOptions) -> Option<Finding> {
    let error = options.discovery_error.as_ref()?;
    Some(Finding {
        code: discovery_error_code(error).to_string(),
        message: error.to_string(),
        suggestion: Some(
            "Validator environment error \u{2014} the program was NOT evaluated; retry, do not edit the program".to_string(),
        ),
        ..Finding::default()
    })
}

fn discovery_error_code(e: &orbital_core_base::behavior_packages::DiscoverError) -> &'static str {
    e.code()
}

/// True when an inline error names a real `uses` import nothing on the `discover()` walk answers, as opposed to a
/// broken loader environment: the install-actionable case.
fn inline_error_needs_install(e: &InlineError) -> bool {
    use crate::loader::LoaderError;
    matches!(
        e,
        InlineError::Loader(LoaderError::PackageNotInstalled { .. })
            | InlineError::Loader(LoaderError::BehaviorPackageNotInstalled { .. })
            | InlineError::Loader(LoaderError::BehaviorNotFound { .. })
    )
}

/// A finding's fix guidance, with the approximate-location note when its span is only the nearest tracked ancestor.
fn located_guidance(resolved: Option<&(SourceSpan, bool)>, existing: Option<&str>) -> Option<String> {
    match resolved {
        Some((_, false)) => {
            let note = "Location is approximate (nearest tracked source line). If the shown line only references a config knob or another trait, the failing expression lives where that value is DECLARED (e.g. the trait's config block default) \u{2014} search the file for the expression named in the message.";
            Some(match existing {
                Some(existing) => format!("{existing} {note}"),
                None => note.to_string(),
            })
        }
        _ => existing.map(str::to_string),
    }
}

fn located_finding(
    locator: Option<&dyn SourceLocator>,
    code: String,
    path: String,
    message: String,
    suggestion: Option<String>,
    guidance: Option<&str>,
) -> Finding {
    let resolved = locator.and_then(|l| l.locate(&path));
    Finding {
        fix_guidance: located_guidance(resolved.as_ref(), guidance),
        position: resolved.map(|(span, exact)| SourcePosition::of(span, exact)),
        code,
        path,
        message,
        suggestion,
        ..Finding::default()
    }
}

/// `locales/<locale>/<app>.json` beside `path`, one entry per locale folder plus every declared locale.
fn load_catalogs(
    path: &Path,
    name: &str,
    declared: &[String],
    reads: &orbital_core_base::read_set::ReadRecorder,
) -> std::collections::BTreeMap<String, Result<Option<serde_json::Value>, String>> {
    let dir = path.parent().unwrap_or(Path::new(".")).join("locales");
    reads.note(&dir);
    let mut locales: std::collections::BTreeSet<String> = declared.iter().cloned().collect();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            reads.note(&entry.path().join(format!("{name}.json")));
            if entry.path().join(format!("{name}.json")).is_file() {
                locales.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    locales
        .into_iter()
        .map(|locale| {
            let file = dir.join(&locale).join(format!("{name}.json"));
            reads.note(&file);
            let parsed = if file.is_file() {
                std::fs::read_to_string(&file)
                    .map_err(|e| e.to_string())
                    .and_then(|text| from_json_str(&text).map_err(|e| e.to_string()))
                    .map(Some)
            } else {
                Ok(None)
            };
            (locale, parsed)
        })
        .collect()
}

fn secret_flow_finding(violation: &orbital_core_base::secrets::SecretFlowViolation, path: String) -> Finding {
    Finding::new(
        violation.code().to_string(),
        path,
        violation.message(),
        Some(violation.suggestion().to_string()),
    )
}

fn own_secret_findings(schema: &OrbitalSchema) -> Vec<Finding> {
    let Ok(program) = serde_json::to_value(schema) else {
        return Vec::new();
    };
    orbital_core_base::secrets::secret_flow_violations(&program)
        .iter()
        .map(|v| secret_flow_finding(v, v.path().to_string()))
        .collect()
}

/// The secret-flow rules over every behavior file `uses` loaded: an atom types its own knobs, so it is walked as
/// parsed, not as inlined.
/// What a program's resolution told its inline session that validation reports: the secret findings of every file it
/// loaded and the knobs each composed effect read. Taken where the program is resolved, so validation reads that
/// resolution instead of inlining the program a second time.
#[derive(Debug, Clone, Default)]
pub struct ResolveDiagnostics {
    secret_findings: Vec<Finding>,
    knob_reads: Vec<(String, String, orbital_core_eval::link::overrides::EffectKnobRead)>,
}

impl ResolveDiagnostics {
    pub fn take(session: &InlineSession) -> Self {
        ResolveDiagnostics { secret_findings: used_secret_findings(session), knob_reads: session.take_knob_reads() }
    }
}

/// A program already resolved where it was read, and what its resolution reported.
pub struct HeldResolution<'a> {
    pub program: OrbitalSchema,
    pub diagnostics: &'a ResolveDiagnostics,
}

fn used_secret_findings(session: &InlineSession) -> Vec<Finding> {
    let mut findings = Vec::new();
    session.each_loaded_schema(&mut |loaded| {
        let Ok(program) = serde_json::to_value(&loaded.schema) else {
            return;
        };
        for v in orbital_core_base::secrets::secret_flow_violations(&program) {
            findings.push(secret_flow_finding(&v, format!("{}: {}", loaded.schema.name, v.path())));
        }
    });
    findings
}

/// The `ORB_I18N_*` rules over a program's own `i18n/t` calls and its catalogs.
fn catalog_findings(schema: &OrbitalSchema, path: &Path, reads: &orbital_core_base::read_set::ReadRecorder) -> Vec<Finding> {
    use orbital_core_base::messages::{check_catalogs, CatalogIssue};
    let declared: Vec<String> = schema.locales.iter().flatten().map(ToString::to_string).collect();
    let mut catalogs = std::collections::BTreeMap::new();
    let mut issues = Vec::new();
    let carried = schema.messages.as_ref();
    if let Some(carried) = carried {
        let prefix = format!("{}{}", schema.name, orbital_core_base::messages::NAMESPACE_SEPARATOR);
        for locale in &declared {
            let own = carried.get(locale).map(|messages| {
                serde_json::Value::Object(
                    messages
                        .iter()
                        .filter_map(|(key, text)| key.strip_prefix(&prefix).map(|k| (k.to_string(), serde_json::Value::String(text.clone()))))
                        .collect(),
                )
            });
            catalogs.insert(locale.clone(), own);
        }
    }
    for (locale, loaded) in load_catalogs(path, &schema.name, &declared, reads) {
        if carried.is_some() && declared.contains(&locale) {
            continue;
        }
        match loaded {
            Ok(value) => {
                catalogs.insert(locale, value);
            }
            Err(detail) => issues.push(CatalogIssue::CatalogInvalid { locale, detail }),
        }
    }
    let Ok(program) = serde_json::to_value(schema) else {
        return Vec::new();
    };
    let knob_keys = orbital_core_base::messages::config_message_keys(schema);
    issues.extend(check_catalogs(&program, &knob_keys, &schema.name, schema.locales.is_some().then_some(declared.as_slice()), &catalogs));
    issues
        .into_iter()
        .map(|issue| Finding::new(issue.code().to_string(), "locales".to_string(), issue.message(), None))
        .collect()
}

/// The `ORB_I18N_*` findings alone for one lowered program, checked against the catalogs beside `path`, as
/// [`validate_parsed`] reports them: no inline and no validator runs.
pub fn catalog_report(schema: &OrbitalSchema, path: &Path) -> Report {
    Report { errors: catalog_findings(schema, path, &Default::default()), ..Report::default() }
}

struct Core {
    errors: Vec<Finding>,
    warnings: Vec<Finding>,
    shape: Option<ProgramShape>,
}

/// What a report reads of the checked program once its checks ran: its counts and each trait's bound entity, by
/// orbital and trait index (a finding's path names them), so the program itself is not held.
#[derive(Clone)]
struct ProgramShape {
    stats: Stats,
    trait_entities: Vec<Vec<Option<String>>>,
}

impl ProgramShape {
    fn of(schema: &OrbitalSchema) -> Self {
        let trait_entities = schema
            .orbitals
            .iter()
            .map(|o| {
                o.traits
                    .iter()
                    .map(|t| match t {
                        TraitReference::Inline(_) | TraitReference::Bound { .. } => orbital_core_eval::link::linked(t).and_then(|td| td.linked_entity.clone()),
                        TraitReference::Reference { .. } => None,
                    })
                    .collect()
            })
            .collect();
        let stats = Stats {
            orbitals: schema.orbitals.len(),
            entities: schema.orbitals.len(),
            traits: schema.orbitals.iter().map(|o| o.traits.len()).sum(),
            pages: schema.orbitals.iter().filter_map(|o| o.pages.as_ref()).map(|p| p.len()).sum(),
        };
        Self { stats, trait_entities }
    }
}

fn inline_failure(e: &InlineError, options: &CompilerOptions, locator: Option<&dyn SourceLocator>) -> Finding {
    use crate::loader::LoaderError;
    let is_infra = matches!(
        e,
        InlineError::Loader(LoaderError::StdLibNotConfigured)
            | InlineError::Loader(LoaderError::ScopedPackageNotConfigured(_))
            | InlineError::Loader(LoaderError::BehaviorAmbiguous { .. })
            | InlineError::Loader(LoaderError::PrefixConflict(_))
    );
    let needs_install = inline_error_needs_install(e);
    let lookup = match e {
        InlineError::Loader(LoaderError::BehaviorNotFound { name, .. }) => {
            crate::loader::retired_behavior(&options.inline.loader_config.packages, name).map(|r| r.map(|r| (name.as_str(), r)))
        }
        _ => Ok(None),
    };
    let mut message = format!("Failed to resolve external references: {e}");
    let retired = match lookup {
        Ok(found) => found,
        Err(unread) => {
            message.push_str(&format!(" (the retired behaviors list could not be read: {unread})"));
            None
        }
    };
    if let Some((name, r)) = &retired {
        message = r.message(name);
    }
    if is_infra {
        let lc = &options.inline.loader_config;
        message.push_str(&format!(
            " [loader env: installed_packages={}, std_lib_path_set={}]",
            lc.packages.len(),
            lc.std_lib_path.is_some(),
        ));
    }
    let import = match e {
        InlineError::Loader(LoaderError::InvalidPrimitiveImport(s)) => Some(s.as_str()),
        InlineError::Loader(LoaderError::StdImportNotCanonical { given, .. }) => Some(given.as_str()),
        InlineError::Loader(LoaderError::BehaviorNotFound { name, .. }) => Some(name.as_str()),
        InlineError::Loader(LoaderError::PackageNotInstalled { prefix }) => Some(prefix.as_str()),
        _ => None,
    };
    let position = import
        .and_then(|import| locator?.import_span(import))
        .map(|span| SourcePosition::of(span, false));
    Finding {
        code: if is_infra { "INLINE_INFRA_ERROR".to_string() } else { e.structured_code().to_string() },
        path: e.structured_path().to_string(),
        message,
        suggestion: Some(if is_infra {
            "Validator environment error \u{2014} the schema was NOT evaluated; retry, do not edit the schema".to_string()
        } else if let Some((_, r)) = &retired {
            r.suggestion()
        } else if needs_install {
            "Run `orb add <package>` for the package that declares this behavior, then retry \u{2014} the schema was NOT evaluated.".to_string()
        } else {
            "Check `uses:` imports resolve to known behaviors".to_string()
        }),
        fix_guidance: Some(
            "(schema not fully resolved \u{2014} downstream validation suppressed until this is fixed)".to_string(),
        ),
        position,
        needs_install: needs_install.then_some(true),
        ..Finding::default()
    }
}

fn validate_core(
    input: ValidationInput<'_>,
    options: &CompilerOptions,
    shared: Option<&InlineSession>,
    held: Option<HeldResolution<'_>>,
    joins: Option<&std::collections::HashSet<String>>,
) -> Core {
    let (locator, program_findings) = (input.locator, input.program_findings);
    let compile = !program_findings.iter().any(blocks_compile);
    finish_core(core_parts(input, options, shared, held, compile, joins), program_findings, locator)
}

/// A lint error that stops the compile: an unresolved id reference does not, as the compile's checks read names and
/// the trait beside the unresolved reference must keep being walked (G-ORBITAL-CORE-325).
fn blocks_compile(pf: &ProgramFinding) -> bool {
    matches!(pf.severity, FindingSeverity::Error) && pf.code != "ORB_ID_UNKNOWN_REF"
}

/// A program's findings before the lint's are placed: what [`validate_core`] found up to them, and the compile's own
/// findings when nothing before them was an error (kept apart, as a lint error means the compile never ran).
#[derive(Clone)]
pub struct CoreParts {
    errors: Vec<Finding>,
    warnings: Vec<Finding>,
    compiled: Option<(Vec<Finding>, Vec<Finding>)>,
    shape: Option<ProgramShape>,
    /// The run stopped before the validators (an inline failure): the lint's findings are not placed.
    stopped: bool,
    /// The lint's path prefix of each trait whose entity knob names no entity of the program: its unknown refs follow from that one finding.
    unbound_traits: Vec<String>,
}

/// [`validate_core`]'s findings with the lint's placed: in the same order, and the compile's only when no error came
/// before them.
fn finish_core(parts: CoreParts, program_findings: &[ProgramFinding], locator: Option<&dyn SourceLocator>) -> Core {
    let CoreParts { mut errors, mut warnings, compiled, shape, stopped, unbound_traits } = parts;
    if stopped {
        return Core { errors, warnings, shape: None };
    }
    for pf in program_findings.iter().filter(|pf| !(pf.code == "ORB_ID_UNKNOWN_REF" && unbound_traits.iter().any(|t| pf.path.starts_with(t.as_str())))) {
        let mut f = located_finding(
            locator,
            pf.code.clone(),
            pf.path.clone(),
            pf.message.clone(),
            Some(pf.suggestion.clone()).filter(|s| !s.is_empty()),
            None,
        );
        f.valid_values = pf.valid_values.clone();
        f.entity = pf.entity.clone();
        f.field = pf.field.clone();
        match pf.severity {
            FindingSeverity::Error => errors.push(f),
            FindingSeverity::Warning => warnings.push(f),
        }
    }
    errors.sort_by_key(|e| e.code != "ORB_O_ENTITY_UNMAPPED");
    if errors.iter().all(|e| e.code == "ORB_ID_UNKNOWN_REF") {
        if let Some((compile_errors, compile_warnings)) = compiled {
            errors.extend(compile_errors);
            warnings.extend(compile_warnings);
        }
    }
    if let Some(shape) = shape.as_ref() {
        for f in errors.iter_mut().chain(warnings.iter_mut()).filter(|f| f.entity.is_none()) {
            f.entity = trait_entity_at(&f.path, shape);
        }
    }
    Core { errors, warnings, shape }
}

/// The entity a finding sits on when it lies inside a trait (`orbitals[i …].traits[j …]…`) and its phase named
/// none: that trait's bound entity, so a finding downstream of an import root carries the entity it follows from.
fn trait_entity_at(path: &str, shape: &ProgramShape) -> Option<String> {
    let index = |s: &str| -> Option<(usize, usize)> {
        let close = s.find(']')?;
        Some((s[..close].split(' ').next()?.parse().ok()?, close))
    };
    let rest = path.strip_prefix("orbitals[")?;
    let (orbital, close) = index(rest)?;
    let rest = rest[close + 1..].strip_prefix(".traits[")?;
    let (trait_index, _) = index(rest)?;
    shape.trait_entities.get(orbital)?.get(trait_index)?.clone()
}

/// [`validate_core`] up to the lint's findings; `compile` runs the compile when nothing before it was an error.
fn core_parts(
    input: ValidationInput<'_>,
    options: &CompilerOptions,
    shared: Option<&InlineSession>,
    held: Option<HeldResolution<'_>>,
    compile: bool,
    joins: Option<&std::collections::HashSet<String>>,
) -> CoreParts {
    let ValidationInput {
        mut schema,
        resources_beside,
        locator,
        language,
        path,
        extra_patterns,
        service_registry,
        program_findings: _,
    } = input;
    let lazy_plan = crate::phases::lazy::join_lazy(&mut schema);
    let (mut errors, mut warnings): (Vec<Finding>, Vec<Finding>) = (Vec::new(), Vec::new());
    errors.extend(own_secret_findings(&schema));
    if let Some(resources) = resources_beside {
        errors.extend(catalog_findings(&schema, resources, &options.inline.loader_config.reads));
        if let Some(public) = &schema.public_dir {
            options.inline.loader_config.reads.note(&resources.parent().unwrap_or(Path::new(".")).join(AsRef::<str>::as_ref(public)));
            if let Err(message) = crate::phases::public::resolve_public_dir(resources, public) {
                errors.push(Finding::new("ORB_PUBLIC_DIR_INVALID".to_string(), "publicDir".to_string(), message, None));
            }
        }
    }

    // An inline failure is fatal for this run: validators index inline traits only, so validating a half-inlined
    // schema manufactures spurious findings that bury the real cause.
    let (secret_findings, knob_reads) = match held {
        Some(held) => {
            schema = held.program;
            (held.diagnostics.secret_findings.clone(), held.diagnostics.knob_reads.clone())
        }
        None => {
            let session = shared.cloned().unwrap_or_default();
            let mut inline_opts = options.inline.clone();
            inline_opts.session = Some(session.clone());
            let resolved_input = match crate::phases::already_resolved(&schema, Some(path)) {
                Ok(resolved) => resolved,
                Err(e) => {
                    errors.push(Finding::new("ORB_RESOLVED_CONTRACT".to_string(), String::new(), e.to_string(), None));
                    return CoreParts { errors, warnings, compiled: None, shape: None, stopped: true, unbound_traits: Vec::new() };
                }
            };
            if !resolved_input {
                let (mut orbital_refs, mut uses_configs) = (Vec::new(), Vec::new());
                let inlined = tracing::info_span!(target: ns::COMPILER, "inline").in_scope(|| {
                    inline_schema_with_orbital_diagnostics(&mut schema, &inline_opts, Some(path), &mut orbital_refs, &mut uses_configs)
                });
                if let Err(e) = inlined {
                    errors.push(inline_failure(&e, options, locator));
                    return CoreParts { errors, warnings, compiled: None, shape: None, stopped: true, unbound_traits: Vec::new() };
                }
                tracing::info_span!(target: ns::COMPILER, "enrich").in_scope(|| enrich_schema(&mut schema, &options.enrichment));
                if let Err(e) = crate::phases::lazy::check_lazy_split(&schema, &lazy_plan) {
                    errors.push(Finding::new(e.structured_code().to_string(), e.structured_path().to_string(), e.to_string(), None));
                }
            }

            (used_secret_findings(&session), session.take_knob_reads())
        }
    };
    errors.extend(secret_findings);
    let knob_notes = effect_knob_notes(&schema, knob_reads);

    for path in orbital_core_base::messages::render_only_violations(&orbital_core_eval::link::linked_program(&schema)) {
        errors.push(Finding::new(
            "ORB_I18N_RENDER_ONLY".to_string(),
            path,
            "`i18n/t` and `@locale` are render-time \u{2014} use them only inside `render-ui`".to_string(),
            None,
        ));
    }

    let comprehensive = tracing::info_span!(target: ns::COMPILER, "validate").in_scope(|| {
        validate_comprehensive_full(&schema, extra_patterns, language, service_registry)
    });
    let unbound = undeclared_entity_knobs(&schema);
    for knob in &unbound {
        errors.push(located_finding(locator, "ORB_T_CONFIG_SHAPE_MISMATCH".to_string(), knob.path.clone(), knob.message.clone(), Some(knob.suggestion.clone()), None));
    }
    errors.extend(comprehensive.errors.iter().filter(|e| !(e.code.to_string().starts_with("ORB_X_") && unbound.iter().any(|k| e.path.starts_with(&k.trait_path)))).map(|e| {
        let mut f = located_finding(
            locator,
            e.code.to_string(),
            e.path.clone(),
            e.message.clone(),
            knob_noted(&knob_notes, &e.code.to_string(), &e.path, e.suggestion.clone()),
            e.fix_guidance.as_deref(),
        );
        f.expected_shape = e.expected_shape.clone();
        f.valid_values = e.valid_values.clone();
        f.entity = e.entity.clone();
        f.field = e.field.clone();
        f
    }));
    warnings.extend(comprehensive.warnings.iter().map(|w| {
        let mut f =
            located_finding(locator, w.code.to_string(), w.path.clone(), w.message.clone(), w.suggestion.clone(), None);
        f.entity = w.entity.clone();
        f.field = w.field.clone();
        f
    }));

    // Compile runs only on an accepted program: a rejected one would get its root cause restated as COMPILATION_ERROR.
    let shape = ProgramShape::of(&schema);
    let mut compile_options = CompilerOptions::from_env();
    compile_options.inline.skip_inline = true;
    let mut compiled = None;
    if compile && errors.is_empty() {
        let (mut errors, mut warnings) = (Vec::new(), Vec::new());
        let built = match joins {
            Some(joined) => {
                compile_options.skip_validation = true;
                crate::phases::validate_schema_joining(&schema, joined.clone())
                    .map_err(crate::phases::CompilerError::from)
                    .and_then(|()| compile_schema(schema, &compile_options))
            }
            None => compile_schema(schema, &compile_options),
        };
        match tracing::info_span!(target: ns::COMPILER, "compile").in_scope(|| built) {
            Ok(module) => {
                for e in &OirValidator::new(&module).joining(joins.cloned().unwrap_or_default()).validate().errors {
                    let is_error = e.severity == ValidationSeverity::Error;
                    let finding = Finding {
                        code: if is_error { "OIR_ERROR" } else { "OIR_WARNING" }.to_string(),
                        path: e.path.clone(),
                        message: e.message.clone(),
                        ..Finding::default()
                    };
                    if is_error { errors.push(finding) } else { warnings.push(finding) }
                }
                for w in crate::type_infer::collect_guard_type_warnings(&module) {
                    warnings.push(Finding { message: w, ..Finding::default() });
                }
                for e in crate::type_infer::collect_listen_key_type_errors(&module) {
                    errors.push(Finding { code: "ORB_X_LISTEN_KEY_NOT_STRING".to_string(), message: e, ..Finding::default() });
                }
                for e in crate::type_infer::collect_tick_at_type_errors(&module) {
                    errors.push(Finding { code: "ORB_X_TICK_AT_NOT_INSTANT".to_string(), message: e, ..Finding::default() });
                }
            }
            Err(e) => errors.push(Finding::new(
                "COMPILATION_ERROR".to_string(),
                String::new(),
                format!("Compilation error: {e}"),
                None,
            )),
        }
        compiled = Some((errors, warnings));
    }
    let unbound_traits = unbound.into_iter().map(|k| k.lint_trait_path).collect();
    CoreParts { errors, warnings, compiled, shape: Some(shape), stopped: false, unbound_traits }
}

/// A trait's `entity`-typed knob naming an entity the program neither declares nor `expects`.
struct UnboundEntityKnob {
    trait_path: String,
    lint_trait_path: String,
    path: String,
    message: String,
    suggestion: String,
}

/// Every trait `entity` knob whose value names no entity of the program: a composed atom's own default (std-stats'
/// `rowEntity = StatsRow`) names an entity composing does not bring, so every type the trait reads through it is
/// unknown. That is one root finding; the expression-type findings inside the trait follow from it and are not shown.
/// Per transition-effect path of a composed trait, the note naming the binding knobs that effect read before they
/// were substituted: an error inside a substituted value otherwise points only into the behavior's own body.
fn effect_knob_notes(
    schema: &OrbitalSchema,
    reads: Vec<(String, String, orbital_core_eval::link::overrides::EffectKnobRead)>,
) -> Vec<(String, String)> {
    let mut notes = Vec::new();
    for (orbital_name, trait_name, read) in reads {
        let Some((i, orbital)) = schema.orbitals.iter().enumerate().find(|(_, o)| o.name == orbital_name) else { continue };
        let Some((j, def)) = orbital.traits.iter().enumerate().find_map(|(j, t)| match t {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => orbital_core_eval::link::linked(t).filter(|def| def.name == trait_name).map(|def| (j, def)),
            TraitReference::Reference { .. } => None,
        }) else {
            continue;
        };
        let path = format!(
            "orbitals[{i} ({orbital_name})].traits[{j} ({trait_name})].stateMachine.transitions[{}].effects[{}]",
            read.transition, read.effect
        );
        let knobs = read.knobs.iter().map(|(k, v)| format!("`{k}` (= {v:?})")).collect::<Vec<_>>().join(", ");
        let which = if read.knobs.len() == 1 { "a knob" } else { "knobs" };
        let entity = def.linked_entity.as_deref().unwrap_or("its entity");
        notes.push((
            path,
            format!(
                "This line reads {knobs}, {which} of the composed trait {trait_name}; a knob's value may name a field {entity} lacks: set the knob in {trait_name}'s config to one {entity} has."
            ),
        ));
    }
    notes
}

fn knob_noted(notes: &[(String, String)], code: &str, path: &str, suggestion: Option<String>) -> Option<String> {
    if !code.starts_with("ORB_X_") {
        return suggestion;
    }
    let Some((_, note)) = notes.iter().find(|(at, _)| {
        path.strip_prefix(at.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('.') || rest.starts_with('['))
    }) else {
        return suggestion;
    };
    Some(match suggestion {
        Some(rest) if !rest.is_empty() => format!("{note} {rest}"),
        _ => note.clone(),
    })
}

fn undeclared_entity_knobs(schema: &OrbitalSchema) -> Vec<UnboundEntityKnob> {
    let mut known: Vec<&str> = Vec::new();
    for orbital in &schema.orbitals {
        for entity in orbital.entity_refs() {
            match entity {
                EntityRef::Inline(def) => known.push(def.name.as_str()),
                EntityRef::Extends(_) | EntityRef::Reference(_) => return Vec::new(),
            }
        }
        for expect in orbital.expects.iter().flatten() {
            match expect {
                ExpectDeclaration::Entity { name, .. } => known.push(name.as_str()),
                ExpectDeclaration::Identity { name: Some(name), .. } => known.push(name.as_str()),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    for (i, orbital) in schema.orbitals.iter().enumerate() {
        for (j, tr) in orbital.traits.iter().enumerate() {
            let Some(def) = orbital_core_eval::link::linked(tr) else { continue };
            for (knob, field) in def.config.iter().flatten() {
                if field.field_type != "entity" {
                    continue;
                }
                let Some(entity) = field.default.as_ref().and_then(|d| d.as_str()) else { continue };
                if entity.is_empty() || entity.starts_with('@') || entity.contains('.') || known.contains(&entity) {
                    continue;
                }
                let trait_path = format!("orbitals[{i} ({})].traits[{j} ({})]", orbital.name, def.name);
                found.push(UnboundEntityKnob {
                    lint_trait_path: format!("orbitals[{i} ({})].traits[{j}].", orbital.name),
                    path: format!("{trait_path}.config.{knob}"),
                    trait_path,
                    message: format!(
                        "Trait '{}' config knob '{knob}' names entity '{entity}', which this program does not declare (a composed behavior's default names its own entity); every type the trait reads through it is unknown",
                        def.name
                    ),
                    suggestion: format!("set `{knob}` to one of this program's entities: {}", known.join(", ")),
                });
            }
        }
    }
    found
}

/// Validates one parsed program: the report every renderer (text, JSON, `orb mcp`, `orb compile`'s gate) reads.
/// Never bails on a finding; a failure that stops validation is the report's one error.
pub fn validate_parsed(input: ValidationInput<'_>, options: &CompilerOptions) -> Report {
    if let Some(refused) = discovery_refusal(options) {
        return Report::refused(refused);
    }
    report_of(validate_core(input, options, None, None, None))
}

/// [`validate_parsed`] reading `held`, the program's resolution where it was read: the parsed program in `input` is
/// checked only for what its own source declares (its secrets, catalogs and public dir).
pub fn validate_held(input: ValidationInput<'_>, held: HeldResolution<'_>, options: &CompilerOptions) -> Report {
    if let Some(refused) = discovery_refusal(options) {
        return Report::refused(refused);
    }
    report_of(validate_core(input, options, None, Some(held), None))
}

/// [`validate_parsed`] before the lint's findings are known (its `program_findings` are not read): what
/// [`report_with_findings`] completes, as `validate_parsed` with them would answer.
pub fn prepare_parsed(input: ValidationInput<'_>, options: &CompilerOptions) -> Result<CoreParts, Report> {
    if let Some(refused) = discovery_refusal(options) {
        return Err(Report::refused(refused));
    }
    Ok(core_parts(input, options, None, None, true, None))
}

/// [`prepare_parsed`] reading `held`, as [`validate_held`] reads it.
pub fn prepare_held(input: ValidationInput<'_>, held: HeldResolution<'_>, options: &CompilerOptions) -> Result<CoreParts, Report> {
    if let Some(refused) = discovery_refusal(options) {
        return Err(Report::refused(refused));
    }
    Ok(core_parts(input, options, None, Some(held), true, None))
}

/// The report [`validate_parsed`] answers for the prepared program with the lint's `program_findings` placed.
pub fn report_with_findings(parts: &CoreParts, program_findings: &[ProgramFinding], locator: Option<&dyn SourceLocator>) -> Report {
    report_of(finish_core(parts.clone(), program_findings, locator))
}

fn report_of(core: Core) -> Report {
    let stats = core.shape.map(|shape| shape.stats);
    Report { errors: core.errors, warnings: core.warnings, stats }
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_str};
    use super::*;

    fn orb(transition_to: &str) -> OrbitalSchema {
        let text = format!(
            r#"{{"name":"probe","version":"1.0.0","orbitals":[{{"name":"Probe",
            "entity":{{"name":"Item","persistence":"runtime","fields":[{{"name":"id","type":"string","required":true}}]}},
            "traits":[{{"name":"Counter","linkedEntity":"Item","stateMachine":{{
              "states":[{{"name":"idle","isInitial":true}}],"events":[{{"key":"GO"}}],
              "transitions":[{{"from":"idle","to":"{transition_to}","event":"GO","effects":[]}}]}}}}]}}]}}"#
        );
        orbital_core_base::schema::parse_schema(&text).expect("fixture parses")
    }

    struct EveryPathAt(SourceSpan, bool);

    impl SourceLocator for EveryPathAt {
        fn locate(&self, _: &str) -> Option<(SourceSpan, bool)> {
            Some((self.0, self.1))
        }
        fn import_span(&self, _: &str) -> Option<SourceSpan> {
            None
        }
    }

    fn report(schema: OrbitalSchema, locator: Option<&dyn SourceLocator>, findings: &[ProgramFinding]) -> Report {
        let path = std::env::temp_dir().join("orb-validation-report.orb");
        validate_parsed(
            ValidationInput {
                schema,
                resources_beside: None,
                locator,
                language: SchemaLanguage::English,
                path: &path,
                extra_patterns: None,
                service_registry: crate::embedded::baked_service_registry().clone(),
                program_findings: findings,
            },
            &CompilerOptions::from_env(),
        )
    }

    #[test]
    fn a_finding_inside_a_trait_sits_on_that_traits_entity() {
        let follow_on = ProgramFinding { path: "orbitals[0 (Probe)].traits[0 (Counter)].stateMachine.transitions[0]".into(), ..lint() };
        let reported = report(orb("idle"), None, &[follow_on]);
        let f = reported.warnings.iter().find(|f| f.code == "LINT_X").expect("the lint finding");
        assert_eq!(f.entity.as_deref(), Some("Item"));
    }

    #[test]
    fn control_a_finding_outside_any_trait_names_no_entity_it_did_not_raise() {
        let reported = report(orb("idle"), None, &[lint()]);
        let f = reported.warnings.iter().find(|f| f.code == "LINT_X").expect("the lint finding");
        assert_eq!(f.entity, None);
    }

    #[test]
    fn control_a_finding_that_names_its_entity_keeps_it() {
        let own = ProgramFinding { path: "orbitals[0].traits[0].stateMachine".into(), entity: Some("Other".into()), ..lint() };
        let reported = report(orb("idle"), None, &[own]);
        let f = reported.warnings.iter().find(|f| f.code == "LINT_X").expect("the lint finding");
        assert_eq!(f.entity.as_deref(), Some("Other"));
    }

    #[test]
    fn an_undefined_target_state_is_an_error_and_a_defined_one_is_not() {
        let broken = report(orb("ghost"), None, &[]);
        assert!(!broken.errors.is_empty());
        let clean = report(orb("idle"), None, &[]);
        assert!(clean.errors.is_empty(), "{:?}", clean.errors.iter().map(Finding::render).collect::<Vec<_>>());
        assert_eq!(clean.stats.map(|s| s.orbitals), Some(1));
    }

    fn lint() -> ProgramFinding {
        ProgramFinding {
            code: "LINT_X".into(),
            path: "orbitals[0]".into(),
            message: "lint".into(),
            suggestion: String::new(),
            severity: FindingSeverity::Warning,
            valid_values: None,
            entity: None,
            field: None,
        }
    }

    #[test]
    fn findings_take_their_position_from_the_locator() {
        let span = SourceSpan { line: 7, col: 3, len: 4 };
        let exact = report(orb("idle"), Some(&EveryPathAt(span, true)), &[lint()]);
        let position = exact.warnings.iter().find(|f| f.code == "LINT_X").and_then(|f| f.position).expect("located");
        assert_eq!((position.line, position.column, position.end_column, position.approximate), (7, 3, 7, false));
        let near = report(orb("idle"), Some(&EveryPathAt(span, false)), &[lint()]);
        let located = near.warnings.iter().find(|f| f.code == "LINT_X").expect("lint");
        assert!(located.position.expect("located").approximate);
        let control = report(orb("idle"), None, &[lint()]);
        assert!(control.warnings.iter().find(|f| f.code == "LINT_X").expect("lint").position.is_none());
    }

    #[test]
    fn a_program_finding_joins_the_errors_or_the_warnings_by_its_severity() {
        let finding = |severity| ProgramFinding {
            code: "LINT_X".into(),
            path: "orbitals[0]".into(),
            message: "lint".into(),
            suggestion: String::new(),
            severity,
            valid_values: None,
            entity: None,
            field: None,
        };
        let as_error = report(orb("idle"), None, &[finding(FindingSeverity::Error)]);
        assert_eq!(as_error.errors.iter().filter(|f| f.code == "LINT_X").count(), 1);
        let as_warning = report(orb("idle"), None, &[finding(FindingSeverity::Warning)]);
        assert!(as_warning.errors.is_empty());
        assert_eq!(as_warning.warnings.iter().filter(|f| f.code == "LINT_X").count(), 1);
    }

    #[test]
    fn a_program_finding_keeps_its_entity_and_field_in_the_report() {
        let named: ProgramFinding = from_json_str(
            r#"{"code":"LINT_X","path":"orbitals[0]","message":"m","severity":"error","entity":"Other","field":"ownerId"}"#,
        )
        .unwrap();
        let bare: ProgramFinding =
            from_json_str(r#"{"code":"LINT_Y","path":"orbitals[0]","message":"m","severity":"error"}"#).unwrap();
        let found = report(orb("idle"), None, &[named, bare]);
        let named = found.errors.iter().find(|f| f.code == "LINT_X").expect("named");
        assert_eq!(
            (named.entity.as_deref(), named.field.as_deref()),
            (Some("Other"), Some("ownerId"))
        );
        let bare = found.errors.iter().find(|f| f.code == "LINT_Y").expect("control");
        assert!(bare.entity.is_none() && bare.field.is_none());
    }

    fn prepared_report(schema: OrbitalSchema, findings: &[ProgramFinding]) -> Report {
        let path = std::env::temp_dir().join("orb-validation-report.orb");
        let parts = prepare_parsed(
            ValidationInput {
                schema,
                resources_beside: None,
                locator: None,
                language: SchemaLanguage::English,
                path: &path,
                extra_patterns: None,
                service_registry: crate::embedded::baked_service_registry().clone(),
                program_findings: &[],
            },
            &CompilerOptions::from_env(),
        )
        .expect("prepared");
        report_with_findings(&parts, findings, None)
    }

    fn rendered(report: &Report) -> String {
        format!("{report:?}")
    }

    #[test]
    fn a_prepared_report_with_the_lint_findings_is_the_report_validated_with_them() {
        let lint_error = ProgramFinding { severity: FindingSeverity::Error, ..lint() };
        for (to, findings) in [("idle", vec![]), ("idle", vec![lint()]), ("idle", vec![lint_error.clone()]), ("ghost", vec![lint_error.clone(), lint()])] {
            assert_eq!(rendered(&prepared_report(orb(to), &findings)), rendered(&report(orb(to), None, &findings)), "{to} {findings:?}");
        }
    }

    #[test]
    fn control_the_compiles_findings_join_only_when_no_error_came_before_them() {
        let compiled = (vec![Finding::new("OIR_ERROR".into(), "p".into(), "c".into(), None)], vec![Finding::new("OIR_WARNING".into(), "p".into(), "w".into(), None)]);
        let parts = CoreParts { errors: vec![], warnings: vec![], compiled: Some(compiled), shape: None, stopped: false, unbound_traits: Vec::new() };
        let clean = finish_core(parts.clone(), &[lint()], None);
        assert_eq!(clean.errors.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), ["OIR_ERROR"]);
        assert_eq!(clean.warnings.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), ["LINT_X", "OIR_WARNING"]);
        let lint_error = ProgramFinding { severity: FindingSeverity::Error, ..lint() };
        let refused = finish_core(parts, &[lint_error], None);
        assert_eq!(refused.errors.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), ["LINT_X"]);
        assert!(refused.warnings.is_empty());
    }

    /// G-ORB-707: an unmapped cross-orbital entity is the root cause, so it is read before the findings that follow from it.
    #[test]
    fn an_unmapped_entity_is_listed_before_the_findings_that_follow_from_it() {
        let parts = CoreParts { errors: vec![Finding::new("ORB_OBJECT_PATH_UNDECLARED".into(), "p".into(), "c".into(), None)], warnings: vec![], compiled: None, shape: None, stopped: false, unbound_traits: Vec::new() };
        let unmapped = ProgramFinding { code: "ORB_O_ENTITY_UNMAPPED".into(), severity: FindingSeverity::Error, ..lint() };
        let core = finish_core(parts.clone(), &[unmapped], None);
        assert_eq!(core.errors.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), ["ORB_O_ENTITY_UNMAPPED", "ORB_OBJECT_PATH_UNDECLARED"]);
        let other = ProgramFinding { severity: FindingSeverity::Error, ..lint() };
        let control = finish_core(parts, &[other], None);
        assert_eq!(control.errors.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), ["ORB_OBJECT_PATH_UNDECLARED", "LINT_X"]);
    }

    #[test]
    fn edge_a_stopped_run_places_no_lint_finding() {
        let parts = CoreParts { errors: vec![Finding::new("ORB_INLINE".into(), String::new(), "x".into(), None)], warnings: vec![], compiled: None, shape: None, stopped: true, unbound_traits: Vec::new() };
        let core = finish_core(parts, &[lint()], None);
        assert_eq!(core.errors.len(), 1);
        assert!(core.warnings.is_empty());
    }

    #[test]
    fn warnings_fail_only_under_the_zero_zero_bar() {
        assert!(passes(0, 3, false));
        assert!(!passes(0, 1, true));
        assert!(!passes(1, 0, false));
        assert!(passes(0, 0, true));
    }

    #[test]
    fn the_text_line_is_rendered_from_the_finding_alone() {
        let finding = Finding {
            code: "ORB_X".into(),
            path: "orbitals.A".into(),
            message: "broken".into(),
            suggestion: Some("fix it".into()),
            ..Finding::default()
        };
        assert_eq!(finding.render(), "[ORB_X] orbitals.A: broken \u{1f4a1} fix it");
        let pathless = Finding { path: String::new(), suggestion: None, ..finding };
        assert_eq!(pathless.render(), "[ORB_X] broken");
        let codeless = Finding { code: String::new(), message: "guard".into(), ..pathless };
        assert_eq!(codeless.render(), "guard");
    }

    fn translated(messages: Option<serde_json::Value>) -> OrbitalSchema {
        let mut program = serde_json::json!({"name":"probe","version":"1.0.0","locales":["en","ar"],"orbitals":[{"name":"Probe",
            "entity":{"name":"Item","persistence":"runtime","fields":[{"name":"id","type":"string","required":true}]},
            "traits":[{"name":"Counter","linkedEntity":"Item","stateMachine":{
              "states":[{"name":"idle","isInitial":true}],"events":[{"key":"GO"}],
              "transitions":[{"from":"idle","to":"idle","event":"GO","effects":[["render-ui","main",{"type":"alert","title":["i18n/t","probe:hello"]}]]}]}}]}]});
        if let Some(messages) = messages {
            program["messages"] = messages;
        }
        orbital_core_base::schema::parse_schema(&program.to_string()).expect("fixture parses")
    }

    fn catalog_codes(schema: &OrbitalSchema) -> Vec<String> {
        let nowhere = std::env::temp_dir().join("orb-catalog-probe-nowhere").join("program.orb");
        catalog_findings(schema, &nowhere, &Default::default()).into_iter().map(|f| f.code).collect()
    }

    #[test]
    fn a_resolved_program_is_checked_against_the_messages_it_carries() {
        let carried = translated(Some(serde_json::json!({"en":{"probe:hello":"Hi"},"ar":{"probe:hello":"أهلا"}})));
        assert_eq!(catalog_codes(&carried), Vec::<String>::new());
    }

    #[test]
    fn a_key_missing_from_the_carried_messages_is_reported() {
        let short = translated(Some(serde_json::json!({"en":{},"ar":{"probe:hello":"أهلا"}})));
        assert_eq!(catalog_codes(&short), vec!["ORB_I18N_KEY_MISSING".to_string()]);
        let untranslated = translated(Some(serde_json::json!({"en":{"probe:hello":"Hi"}})));
        assert_eq!(catalog_codes(&untranslated), vec!["ORB_I18N_KEY_UNTRANSLATED".to_string()]);
    }

    #[test]
    fn edge_another_behaviors_carried_messages_do_not_count_as_this_programs() {
        let other = translated(Some(serde_json::json!({"en":{"other:hello":"Hi"},"ar":{"other:hello":"أهلا"}})));
        assert_eq!(catalog_codes(&other), vec!["ORB_I18N_KEY_MISSING".to_string(), "ORB_I18N_KEY_UNTRANSLATED".to_string()]);
    }

    #[test]
    fn control_a_program_without_carried_messages_reads_its_catalog_files() {
        assert_eq!(catalog_codes(&translated(None)), vec!["ORB_I18N_KEY_MISSING".to_string(), "ORB_I18N_KEY_UNTRANSLATED".to_string()]);
    }

    const KNOB_ATOM: &str = r#"{"name":"card-base","version":"1.0.0","orbitals":[{"name":"CardBase",
      "entity":{"name":"Card","persistence":"runtime","fields":[{"name":"id","type":"string","required":true},{"name":"title","type":"string","required":true},{"name":"stage","type":"string","required":true},{"name":"label","type":"string","default":""}]},
      "traits":[{"name":"CardView","entityRebindable":true,"linkedEntity":"Card",
        "config":{"cardBinding":{"type":"string","default":"@item.stage","label":"Card binding"},"heading":{"type":"string","default":"Cards"}},
        "stateMachine":{"states":[{"name":"idle","isInitial":true}],
          "events":[{"key":"OPEN"},{"key":"SHOW","payloadSchema":[{"name":"row","type":"object","entity":"Card","required":true,"properties":[{"name":"id","type":"string","required":true},{"name":"title","type":"string","required":true},{"name":"stage","type":"string","required":true}]}]}],
          "transitions":[
            {"from":"idle","to":"idle","event":"OPEN","effects":[["set","@entity.label","@config.heading"]]},
            {"from":"idle","to":"idle","event":"SHOW","effects":[
              ["set","@entity.label",["default",["array/first",["array/map",["@payload.row"],["fn","item","@item.title"]]],""]],
              ["set","@entity.label",["default",["array/first",["array/map",["@payload.row"],["fn","item","@config.cardBinding"]]],""]],
              ["set","@entity.label",["default",["array/first",["array/map",["@payload.row"],["fn","item","@item.priority"]]],""]]]}]}}]}]}"#;

    fn knob_consumer(config: &str) -> String {
        format!(
            r#"{{"name":"card-consumer","version":"1.0.0","orbitals":[{{"name":"TaskOrbital",
              "uses":[{{"from":"./card-base.orb","as":"Cards"}}],
              "entity":{{"name":"Task","persistence":"runtime","fields":[{{"name":"id","type":"string","required":true}},{{"name":"title","type":"string","required":true}},{{"name":"label","type":"string","default":""}}]}},
              "traits":[{{"ref":"Cards.traits.CardView","name":"TaskCard","linkedEntity":"Task"{config}}}],
              "pages":[{{"name":"TaskPage","path":"/tasks","traits":[{{"ref":"TaskCard"}}]}}]}}]}}"#
        )
    }

    fn undetermined_at(config: &str) -> Vec<(String, String)> {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("card-base.orb"), KNOB_ATOM).expect("write atom");
        let path = dir.path().join("card-consumer.orb");
        std::fs::write(&path, knob_consumer(config)).expect("write consumer");
        let schema = crate::phases::parse::parse_file(&path).expect("consumer parses");
        let found = validate_parsed(
            ValidationInput {
                schema,
                resources_beside: None,
                locator: None,
                language: SchemaLanguage::English,
                path: &path,
                extra_patterns: None,
                service_registry: crate::embedded::baked_service_registry().clone(),
                program_findings: &[],
            },
            &CompilerOptions::from_env(),
        );
        found
            .errors
            .iter()
            .filter(|e| e.code == "ORB_X_OPERATOR_ARG_UNDETERMINED")
            .map(|e| (e.path.clone(), e.suggestion.clone().unwrap_or_default()))
            .collect()
    }

    const KNOB_NOTE: &str = "This line reads `cardBinding` (= \"@item.stage\"), a knob of the composed trait TaskCard";

    #[test]
    fn an_error_on_a_line_that_reads_a_binding_knob_names_the_knob() {
        let found = undetermined_at("");
        let at_knob = found.iter().find(|(path, _)| path.ends_with("transitions[1].effects[1]")).expect("the knob line errs");
        assert!(at_knob.1.starts_with(KNOB_NOTE), "{}", at_knob.1);
    }

    #[test]
    fn control_an_error_on_a_line_that_reads_no_knob_keeps_its_text() {
        let found = undetermined_at("");
        let direct = found.iter().find(|(path, _)| path.ends_with("transitions[1].effects[2]")).expect("the direct line errs");
        assert!(!direct.1.contains("cardBinding"), "{}", direct.1);
    }

    #[test]
    fn control_the_knob_set_to_a_field_the_entity_has_is_no_error() {
        let found = undetermined_at(r#","config":{"cardBinding":{"type":"string","default":"@item.title"}}"#);
        assert!(found.iter().all(|(path, _)| !path.ends_with("transitions[1].effects[1]")), "{found:?}");
        assert!(found.iter().any(|(path, _)| path.ends_with("transitions[1].effects[2]")), "{found:?}");
    }

    #[test]
    fn edge_a_line_reading_a_knob_whose_value_is_plain_text_is_not_attributed() {
        let found = undetermined_at("");
        assert!(found.iter().all(|(_, suggestion)| !suggestion.contains("`heading`")), "{found:?}");
    }
}
