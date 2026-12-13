// Every effect operator the installed table declares, against the kernel and against each client host that answers
// host asks by name. Android and iOS run the Dioxus client, so `native` covers all three.

use orbital_compiler::embedded::operators;
use orbital_core_base::agent_ports::is_agent_port_operator;
use orbital_core_base::effect_types::{parse_effect, Effect};
use orbital_core_base::ir::effects::is_substrate_operator;
use orbital_core_base::runs_on::{runs_on_known, RunsOn};
use orbital_core_base::schema::SExpression;
use orbital_core_base::viewer::{is_identity_effect, is_locale_effect, is_theme_effect};
use orbital_core_eval::evaluator::operators::DISPATCHED_NAMES;

const WEB_HOST: &str = include_str!("../../../orbital-shell-typescript/runtime/kernel/src/kernel/host.ts");
const WEB_ACTIONS: &str = include_str!("../../../orbital-shell-typescript/renderers/web/src/lib/host-actions.ts");
const NATIVE_APP: &str = include_str!("../../../orbital-shell-rust/renderers/dioxus/src/app.rs");
const NATIVE_AUDIO: &str = include_str!("../../../orbital-shell-rust/renderers/dioxus/src/audio.rs");

// G-CROSS-1176: operators the table declares that a host has no handler for.
const PINNED: &[(&str, &str)] = &[
    ("fetch-stream", "kernel"),
    ("notify", "kernel"),
    ("oauth-authorize", "kernel"),
    ("oauth-connection-forget", "kernel"),
    ("oauth-connection-status", "kernel"),
    ("send-server", "native"),
    ("send-server", "web"),
];

/// The parser gives `Custom` for a head it has no variant for; a known head with no operands is its variant or refused.
fn is_custom(name: &str) -> bool {
    let call = SExpression::Array(vec![SExpression::String(name.into())].into());
    matches!(parse_effect(&call).expect("operator table"), Some(Effect::Custom { .. }))
}

fn kernel_answers(name: &str) -> bool {
    !is_custom(name)
        || is_substrate_operator(name)
        || is_agent_port_operator(name)
        || is_identity_effect(name)
        || is_theme_effect(name)
        || is_locale_effect(name)
        || DISPATCHED_NAMES.contains(&name)
        || runs_on_known(name) == Some(RunsOn::Client)
}

/// A client-run operator with no kernel variant reaches the client host as an ask naming it.
fn is_asked_by_name(name: &str) -> bool {
    runs_on_known(name) == Some(RunsOn::Client) && is_custom(name)
}

fn section<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let from = source.find(start).unwrap_or_else(|| panic!("host table start `{start}` is gone"));
    let length = source[from..].find(end).unwrap_or_else(|| panic!("host table end `{end}` is gone"));
    &source[from..from + length]
}

fn web_answers(name: &str) -> bool {
    let tables = [
        section(WEB_HOST, "export async function performHostAsk(", "const SIGN_IN_FIELDS"),
        section(WEB_HOST, "export async function performHostAnswer(", "async function hostAction("),
        section(WEB_ACTIONS, "export async function answerHostAsk(", "\n}\n"),
    ];
    let keys = [format!("op === '{name}'"), format!("op !== '{name}'")];
    tables.iter().any(|table| keys.iter().any(|key| table.contains(key.as_str())))
}

/// A named refusal arm in `route_of` counts as answered: the host declares what it says to that ask.
fn native_answers(name: &str) -> bool {
    let routes = section(NATIVE_APP, "fn route_of(op: &str)", "fn unanswered(");
    let cues = section(NATIVE_AUDIO, "pub fn decode_port(", "pub fn host_ask(");
    let key = format!("\"{name}\"");
    routes.contains(&key) || cues.contains(&key)
}

#[test]
fn the_unhandled_operator_host_pairs_are_exactly_the_pinned_ones() {
    let mut unhandled: Vec<(&str, &str)> = Vec::new();
    for (name, op) in operators().iter() {
        if !op.has_side_effects {
            continue;
        }
        let name = name.as_str();
        if !kernel_answers(name) {
            unhandled.push((name, "kernel"));
        }
        if is_asked_by_name(name) {
            if !web_answers(name) {
                unhandled.push((name, "web"));
            }
            if !native_answers(name) {
                unhandled.push((name, "native"));
            }
        }
    }
    unhandled.sort_unstable();
    let mut pinned = PINNED.to_vec();
    pinned.sort_unstable();
    assert_eq!(unhandled, pinned);
}

#[test]
fn an_effect_nothing_implements_is_not_answered() {
    assert!(!kernel_answers("no/such-effect"));
    assert!(!web_answers("no/such-effect"));
    assert!(!native_answers("no/such-effect"));
}
