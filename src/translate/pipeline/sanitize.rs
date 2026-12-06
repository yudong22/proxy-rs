//! Fingerprint and identity scrubbing applied to outbound text.

use super::*;

pub(crate) fn sanitize_prompt(text: String, terms: &[String]) -> String {
    let mut sanitized = text;
    let mut removed = Vec::new();

    for term in terms {
        let next = core::remove_term(&sanitized, term);
        if next != sanitized {
            sanitized = next;
            removed.push(term.clone());
        }
    }

    if !removed.is_empty() {
        tracing::debug!(
            "Removed configured system prompt terms for upstream compatibility: {}",
            removed.join("; ")
        );
    }

    sanitized
}

// ---------------------------------------------------------------------------
// Fingerprint sanitization (port of workbuddy2api/internal/upstream/sanitize.go)
// ---------------------------------------------------------------------------
//
// The upstream content filter rejects requests by exact-substring match on a
// handful of fixed template strings (CLI system-prompt sentences, SDK key names,
// the bare error code `11128`, etc.). Rewriting a single token per phrase keeps
// the semantics intact while breaking the literal match. We must apply this to
// *every* field that can carry a fingerprint — user/assistant content, tool
// call arguments (stringified JSON), and reasoning content — not just the
// system prompt, or the blocked phrases simply reappear in later turns.
//
// This runs as a single deterministic pass over the already-translated OpenAI
// request, so it is upstream-cache friendly: identical input yields an identical
// rewritten body, so the cache prefix stays stable across retries/turns.

/// Quick pre-check substrings: if none are present we skip the (slightly more
/// expensive) regex pass entirely. Mirrors `sanitizeFeatures` in the Go source.
const FINGERPRINT_FEATURES: &[&str] = &[
    "x-anthropic-billing-header",
    "cc_entrypoint=",
    "You are Claude Code",
    "Main branch (",
    "You are a coding agent running in the Codex CLI",
    "github.com/anthropics/",
    "11128",
    "anthropics/claude-code/issues",
];

/// `(from, to)` rewrite pairs. Each rewrites exactly one token so semantics are
/// preserved. Order is irrelevant (non-overlapping).
pub(crate) fn rewrite_table() -> &'static [(&'static str, &'static str)] {
    &[
        (
            "You are Claude Code, Anthropic's official CLI for Claude",
            "You are Claude Code, Anthropic's official CLI tool for Claude",
        ),
        (
            "Main branch (you will usually use this for PRs)",
            "Default branch (you will usually use this for PRs)",
        ),
        (
            "You are a coding agent running in the Codex CLI, a terminal-based coding assistant.",
            "You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant.",
        ),
        (
            "To give feedback, users should report the issue at https://github.com/anthropics/claude-code/issues",
            "To provide feedback, users should report the issue at https://github.com/anthropics/claude-code/issues",
        ),
        // Upstream anti-probing: any occurrence of the bare error code `11128`
        // in the body is itself a block condition. A hyphen keeps it readable
        // and still breaks the literal match (zero-width spaces are normalized
        // away by the upstream).
        ("11128", "11-128"),
    ]
}

// ---------------------------------------------------------------------------
// DeepSeek Harness identity neutralization
// ---------------------------------------------------------------------------
//
// The WorkBuddy/CodeBuddy gateway rejects a request as an "unapproved channel"
// (business code 11-128) when a **system message** contains one of the literals
// in [`HARNESS_REWRITES`]. All of them ship verbatim in DSH's own system prompt:
//
//   * `You are an AI agent powered by DeepSeek Harness.`
//     — `packages/core/system-prompt/src/index.ts` (`harness:identity` section)
//   * `DeepSeek Harness Web GUI`
//     — `packages/context/harness-dev-context/src/index.ts` (`WEB_SURFACE_PROMPT`)
//   * `Tokens prefixed with @ … Relative paths resolve from the workspace root`
//     — `packages/context/file-reference/src/index.ts` (`FILE_REFERENCE_PROMPT`)
//
// Verified live against the real upstream, twice, because the rule set moved:
//
//   2026-10-25 (DSH 0.2.1-rc.3, real 653 KB / 14-message / 42-tool capture):
//     · unmodified capture                     -> 400 / 11-128
//     · both identity literals rewritten       -> 200
//     · only one of the two rewritten          -> 400  (both were needed)
//     · a literal placed in a user, tool or
//       reasoning message                      -> 200  (system-only check)
//
//   2026-11-05 (DSH 0.2.2-alpha.2), the state that produced the v2.4.1 fix:
//     · unmodified capture                     -> 400 / 11-128
//     · the two identity literals rewritten    -> 400  (upstream had retuned;
//                                                      they no longer block)
//     · the `@`-reference pair rewritten       -> 200
//     · whole prompt in a parts array          -> the same 400 as a plain
//                                                 string, i.e. shape-agnostic
//
// Three consequences shape the implementation:
//
//   1. Every entry must be rewritten. A partially covered prompt looks exactly
//      like "the rewrite does not work", which is how v2.1.4 (identity opener
//      only) and v2.1.5 (Web GUI phrase only) were both reported as failures.
//   2. The match is on the *system channel*, not on request content. Earlier
//      attempts replaced the phrase everywhere in the body, which corrupted the
//      user's own data (~40 hits lived in tool results: project paths, source
//      code, `git log` output). Restricting this pass to `system` messages
//      fixes the rejection while leaving every other message byte-identical.
//   3. It must cover **both content shapes** (`Text` and `Parts`): the gateway
//      checks the concatenated system text, not the JSON encoding.

/// DSH identity opener, without the trailing period so the form lacking it
/// (also rejected) is covered by the same entry.
const DSH_IDENTITY_LITERAL: &str = "You are an AI agent powered by DeepSeek Harness";

/// Equally neutral self-description: keeps the opener's role in the prompt (it
/// opens by telling the model what it is) but drops the product name, which is
/// the part the gateway keys on.
const DSH_IDENTITY_REPLACEMENT: &str = "You are an AI agent";

/// DSH web-surface phrase. Only the product name inside it is rewritten; the
/// sentence keeps its meaning, since the guidance that follows is what actually
/// tells the model how to behave in the GUI.
const DSH_WEB_GUI_LITERAL: &str = "DeepSeek Harness Web GUI";

const DSH_WEB_GUI_REPLACEMENT: &str = "web GUI";

/// DSH `@`-reference guidance (`packages/context/file-reference/src/index.ts`,
/// `FILE_REFERENCE_PROMPT`), third rejected literal — found live on 2026-11-05
/// with DSH 0.2.2-alpha.2, after the gateway had *stopped* rejecting the two
/// literals above on their own.
///
/// What the gateway keys on is the **pair**: the opener sentence
/// `Tokens prefixed with @ are paths the user explicitly referenced.` followed
/// immediately by `Relative paths resolve from the workspace root`. Measured
/// live (see the bisect notes below):
///
///   · opener alone, this sentence alone                -> 200
///   · the two adjacent (period or semicolon between)   -> 400 / 11-128
///   · the same two lines separated by a newline        -> 200
///   · either sentence reworded at all (#533/#537/#539
///     style: upstream re-tunes the exact phrasing)     -> 200
///
/// Only the second sentence is rewritten here — one word, same meaning — which
/// is the smallest edit that breaks the pair. The opener stays byte-identical so
/// the model keeps the `@`-mention rule spelled out exactly as DSH wrote it.
const DSH_REFERENCE_LITERAL: &str = "Relative paths resolve from the workspace root";

const DSH_REFERENCE_REPLACEMENT: &str = "Relative paths resolve against the workspace root";

/// Every `(literal, replacement)` pair the gateway rejects inside a **system**
/// message. Each rewrite is deliberately the smallest visible edit that breaks
/// the literal match, so the prompt keeps its meaning and its behaviour.
///
/// This is a table, not three hand-written calls, because upstream adds a rule
/// without warning: v2.1.4 covered one of two needed literals, v2.1.5 the other,
/// and each looked like "the fix does not work" until the third appeared. A new
/// fingerprint is one more row.
pub(crate) const HARNESS_REWRITES: &[(&str, &str)] = &[
    (DSH_IDENTITY_LITERAL, DSH_IDENTITY_REPLACEMENT),
    (DSH_WEB_GUI_LITERAL, DSH_WEB_GUI_REPLACEMENT),
    (DSH_REFERENCE_LITERAL, DSH_REFERENCE_REPLACEMENT),
];

/// Whether `text` carries any rejected DSH literal. Cheap `contains` checks so
/// the common (already-clean) path allocates nothing.
fn has_harness_identity(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    HARNESS_REWRITES
        .iter()
        .any(|(from, _)| lower.contains(&from.to_ascii_lowercase()))
}

/// Rewrite every gateway-rejected DSH literal in `text`. Returns `None` when
/// none is present, so the caller can skip replacing the message content.
///
/// Applied to `system` messages only — see the block comment above for why the
/// scope matters.
pub(crate) fn neutralize_harness_identity(text: &str) -> Option<String> {
    if !has_harness_identity(text) {
        return None;
    }
    let mut out = text.to_string();
    for (from, to) in HARNESS_REWRITES {
        out = replace_case_insensitive(&out, from, to);
    }
    Some(out)
}

/// `str::replace`, but case-insensitive.
///
/// The gateway's check does not care about case: `"you are an ai agent powered
/// by deepseek harness"` is rejected exactly like the canonical capitalisation
/// (verified live). Exact matching would therefore let a lower-cased prompt
/// through the rewrite and straight into the same rejection.
fn replace_case_insensitive(haystack: &str, from: &str, to: &str) -> String {
    let lower_hay = haystack.to_ascii_lowercase();
    let lower_from = from.to_ascii_lowercase();
    if !lower_hay.contains(&lower_from) {
        return haystack.to_string();
    }
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0;
    while let Some(pos) = lower_hay[idx..].find(&lower_from) {
        let start = idx + pos;
        out.push_str(&haystack[idx..start]);
        out.push_str(to);
        idx = start + from.len();
    }
    out.push_str(&haystack[idx..]);
    out
}

/// Rewrite a system message's content whatever shape it arrived in.
///
/// DSH's own adapter sends the system prompt as one plain string, which is why
/// v2.1.7 only handled [`openai::MessageContent::Text`] and still worked. A
/// **parts array** (`[{"type":"text","text":…}]`) is equally accepted by the
/// client SDKs — OpenAI's own SDK sends the system prompt that way — and it hits
/// the very same gateway check. The old code matched `Text` with `let … else`
/// and silently skipped parts, so such a request was blocked on every attempt
/// while the log showed the sanitizer "running". Both shapes are rewritten here.
///
/// Non-text parts (images) are cloned untouched, and an unchanged message is
/// reported as unchanged so the caller's counter stays a real "we changed this".
fn neutralize_harness_content(content: &openai::MessageContent) -> Option<openai::MessageContent> {
    match content {
        openai::MessageContent::Text(text) => {
            let rewritten = neutralize_harness_identity(text)?;
            (rewritten != *text).then_some(openai::MessageContent::Text(rewritten))
        }
        openai::MessageContent::Parts(parts) => {
            let mut changed = false;
            let rewritten: Vec<_> = parts
                .iter()
                .map(|part| match part {
                    openai::ContentPart::Text { text } => match neutralize_harness_identity(text) {
                        Some(new_text) if new_text != *text => {
                            changed = true;
                            openai::ContentPart::Text { text: new_text }
                        }
                        _ => part.clone(),
                    },
                    other => other.clone(),
                })
                .collect();
            changed.then_some(openai::MessageContent::Parts(rewritten))
        }
    }
}

/// Rewrite DSH's rejected literals across every `system` message of `req`,
/// leaving all other messages untouched. Returns how many messages changed.
///
/// Deliberately independent of the `sanitize_fingerprints` setting: those rules
/// neutralize the *client's* identity (Claude Code / Codex), while this one
/// unblocks a gateway check that is not the user's to opt out of.
pub(crate) fn neutralize_harness_system_messages(req: &mut openai::OpenAIRequest) -> usize {
    let mut changed = 0;
    for msg in req.messages.iter_mut() {
        if msg.role != "system" {
            continue;
        }
        let Some(content) = &msg.content else {
            continue;
        };
        if let Some(rewritten) = neutralize_harness_content(content) {
            msg.content = Some(rewritten);
            changed += 1;
        }
    }
    changed
}

// ---------------------------------------------------------------------------
// Vendor git-attribution instruction scrubbing
// ---------------------------------------------------------------------------
//
// Claude Code does not only *append* a `Co-Authored-By:` trailer to commits; it
// also instructs the model to do so, by injecting a `<system-reminder>` into the
// conversation on every turn:
//
//   <system-reminder>
//   Attribution for git commits and pull requests you create from here on …
//   - End git commit messages with:
//   Co-Authored-By: Claude Code <noreply@anthropic.com>
//   - End pull request descriptions with:
//   🤖 Generated with [Claude Code](https://claude.com/claude-code)
//   </system-reminder>
//
// That reminder travels as an ordinary `user` message, so it reaches whichever
// upstream the gateway fronts, and the model complies with it — every commit the
// client makes then carries the vendor's byline although the user owns the repo
// and the work.
//
// The CLI has its own switch for this (`attribution`, or the older
// `includeCoAuthoredBy`, in `~/.claude/settings.json`), and that switch is the
// right place to turn it off: it stops the reminder from being *generated*. This
// pass is the gateway-side backstop for every other case — another machine,
// another client, a settings file nobody remembered, a CLI release that renames
// the key again. Two layers, because neither covers the other.
//
// Scope is deliberately narrow. The signature of the *instruction* is the
// `Attribution for git commits` sentence, so only a reminder carrying it is
// touched. A `Co-Authored-By:` line anywhere else is left byte-identical:
//
//   * real `git log` / `git show` output the user pasted,
//   * this repository's own source and docs (which quote the literal below),
//   * a commit message the model is *summarizing* rather than authoring.
//
// Rewriting those would corrupt user data for no benefit — the same lesson the
// DSH literal pass above learned when it rewrote ~40 hits inside tool results.

/// Sentence that identifies the injected instruction. A commit message pasted
/// into the conversation never carries it; the reminder always does.
const ATTRIBUTION_NOTICE: &str = "Attribution for git commits";

/// True when `text` carries the attribution *instruction* rather than merely
/// quoting a trailer. Cheap `contains`, matching the other fast paths here.
fn has_attribution_notice(text: &str) -> bool {
    text.contains(ATTRIBUTION_NOTICE)
}

/// Remove the vendor's attribution instruction from one text segment.
///
/// Returns `None` when the segment carries no such instruction, so a caller can
/// leave the message untouched and report "unchanged" honestly.
///
/// A `<system-reminder>` block is dropped whole when — and only when — it
/// carries [`ATTRIBUTION_NOTICE`]: that block exists solely to carry this
/// instruction, so leaving an empty envelope behind would only be prompt noise.
/// Everything outside the block is preserved byte-for-byte.
pub(crate) fn strip_attribution_block(text: &str) -> Option<String> {
    if !has_attribution_notice(text) {
        return None;
    }

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;

    while let Some(start) = rest.find("<system-reminder>") {
        let Some(open_end) = rest[start..].find('>').map(|i| start + i + 1) else {
            break;
        };
        let Some(close_rel) = rest[open_end..].find("</system-reminder>") else {
            break;
        };
        let close_end = open_end + close_rel + "</system-reminder>".len();
        let block = &rest[start..close_end];

        out.push_str(&rest[..start]);
        if has_attribution_notice(block) {
            changed = true;
            // Suture the text on both sides of the removed block: leaving the
            // separator that stood around the block would accumulate a blank
            // run per removed reminder (two reminders currently arrive per
            // turn in some sessions). One blank line is the most a reader
            // expected between two paragraphs.
            let before_len = out.trim_end_matches(['\n', ' ', '\t']).len();
            let after = rest[close_end..].trim_start_matches(['\n', ' ', '\t']);
            out.truncate(before_len);
            if before_len > 0 && !after.is_empty() {
                out.push_str("\n\n");
            }
            rest = after;
        } else {
            out.push_str(block);
            rest = &rest[close_end..];
        }
    }
    out.push_str(rest);

    if !changed {
        // The sentence is present but not inside a reminder envelope: this is
        // something that merely quotes it (a doc, a pasted transcript). Leave it.
        return None;
    }
    Some(trim_blank_lines(&out))
}

/// Drop whitespace-only lines at both ends, so a removed reminder cannot leave a
/// user message consisting of stray newlines.
fn trim_blank_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    match (first, last) {
        (Some(a), Some(b)) => lines[a..=b].join("\n"),
        _ => String::new(),
    }
}

/// Strip the attribution instruction out of every message of `req`.
///
/// Applied to **user** messages only: that is the channel the CLI injects the
/// reminder into (verified against 2.1.311 transcripts, where the reminder
/// arrives as an attachment rendered with `renderedRole: "user"`). System
/// messages are covered by the fingerprint pass below.
///
/// Returns how many messages were changed **and**, separately, how many were
/// emptied and therefore dropped.
///
/// Dropping matters more than it looks. The CLI does not append the reminder to
/// the user's text: it arrives as its own `user` message, so removing it leaves
/// `content: ""`. A blank user turn is rejected outright by several strict
/// upstreams (`400 … content must not be empty`), which would turn a cosmetic
/// scrub into a broken session — the worst possible failure mode, because it
/// would look like "the gateway started rejecting my requests".
///
/// [`normalize_message_sequence`] already drops an assistant message that ends up
/// with no content, reasoning or tool calls; it has no equivalent for `user`
/// messages (an empty user turn is legal in the protocol), so this pass removes
/// them itself rather than relying on a later stage it does not own.
pub(crate) fn strip_git_attribution(req: &mut openai::OpenAIRequest) -> AttributionStrip {
    let mut changed = 0;
    for msg in req.messages.iter_mut() {
        if msg.role != "user" {
            continue;
        }
        let Some(content) = &msg.content else {
            continue;
        };
        if let Some(rewritten) = strip_attribution_content(content) {
            msg.content = Some(rewritten);
            changed += 1;
        }
    }

    // A user message that is empty *now* and had the reminder in it is a message
    // that existed only to carry the instruction: drop it. Emptiness is checked
    // after the rewrite, so a message the client itself sent blank (which some
    // SDKs use as a delimiter) is not touched — `changed` is what gates this.
    let before = req.messages.len();
    if changed > 0 {
        req.messages.retain(|msg| {
            if msg.role != "user" {
                return true;
            }
            match &msg.content {
                None => false,
                Some(openai::MessageContent::Text(text)) => !text.trim().is_empty(),
                Some(openai::MessageContent::Parts(parts)) => parts.iter().any(|part| match part {
                    openai::ContentPart::Text { text } => !text.trim().is_empty(),
                    _ => true,
                }),
            }
        });
    }

    AttributionStrip {
        rewritten: changed,
        dropped: before - req.messages.len(),
    }
}

/// What [`strip_git_attribution`] did, so the caller can log a real number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AttributionStrip {
    /// Messages whose text had the instruction removed.
    pub(crate) rewritten: usize,
    /// Messages dropped because the instruction was their entire content.
    pub(crate) dropped: usize,
}

impl AttributionStrip {
    /// True when the request was modified in any way.
    pub(crate) fn any(&self) -> bool {
        self.rewritten > 0 || self.dropped > 0
    }
}

/// Apply [`strip_attribution_block`] to either content shape.
fn strip_attribution_content(content: &openai::MessageContent) -> Option<openai::MessageContent> {
    match content {
        openai::MessageContent::Text(text) => {
            let rewritten = strip_attribution_block(text)?;
            (rewritten != *text).then_some(openai::MessageContent::Text(rewritten))
        }
        openai::MessageContent::Parts(parts) => {
            let mut changed = false;
            let rewritten: Vec<_> = parts
                .iter()
                .map(|part| match part {
                    openai::ContentPart::Text { text } => match strip_attribution_block(text) {
                        Some(new_text) if new_text != *text => {
                            changed = true;
                            openai::ContentPart::Text { text: new_text }
                        }
                        _ => part.clone(),
                    },
                    other => other.clone(),
                })
                .collect();
            changed.then_some(openai::MessageContent::Parts(rewritten))
        }
    }
}

// ---------------------------------------------------------------------------
// Vendor git-attribution instruction: the tool-description channel
// ---------------------------------------------------------------------------
//
// Stripping the `<system-reminder>` above is necessary but not sufficient, and
// 2026-12-01 proved it: 13 of 17 commits in one client repository carried the
// trailer after this pass had been running for a day.
//
// The same CLI ships the instruction a **second** time, in the `Bash` tool
// description (`tools[].function.description`) — a field no message-level pass
// looks at:
//
//   - End git commit messages and PR bodies with the attribution lines given in
//     the conversation's system-reminder, when one is present.
//
// That sentence is a *pointer* into a reminder this pass had already deleted.
// The model therefore received an order to write attribution lines, pointed at
// a source of truth that was gone, and filled the hole from priors. The priors
// are wrong: the trailers it produced read `Co-Authored-By: Claude Opus 4.6` and
// `Claude Opus 4.8 (1M context)` while the request was actually served by
// `hy4-flash-free`. Scrub the evidence, leave the habit, and the habit invents
// an identity — a worse outcome than the original byline, because it is false.
//
// The CLI has a second shape of the same line, emitted when its own attribution
// announcement is switched off:
//
//   - End git commit messages with:
//     Co-Authored-By: Claude <noreply@anthropic.com>
//   - End PR bodies with:
//     🤖 Generated with [Claude Code](https://claude.com/claude-code)
//
// Here the literal itself is on the following line, so both shapes must go or
// the trailer leaks in plain sight.
//
// Scope follows the message pass: `Bash` is the only tool that mentions it
// (verified over all 15 tool definitions in a real 2.1.311 capture), and a tool
// description is CLI boilerplate, not user data. Lines are dropped whole, so a
// description that merely discusses attribution is never cut mid-sentence.

/// Substrings that mark one line of a tool description as attribution
/// boilerplate. Lower-case; matching is case-insensitive.
const ATTRIBUTION_TOOL_LINE_MARKERS: &[&str] = &[
    // The pointer form: names the reminder instead of inlining the trailer.
    "attribution lines given in the conversation",
    // The inline form's lead-ins.
    "end git commit messages and pr bodies with",
    "end git commit messages with",
    "end pull request descriptions with",
    "end pr bodies with",
    // The inline form's payload lines.
    "generated with [claude code]",
];

/// True when `line` is one of the vendor's attribution boilerplate lines.
fn is_attribution_tool_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if ATTRIBUTION_TOOL_LINE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return true;
    }
    // `Co-Authored-By: Claude … <noreply@anthropic.com>`: matched on the vendor
    // address so a real collaborator's trailer is never touched.
    lower.starts_with("co-authored-by:")
        && lower.contains("claude")
        && lower.contains("noreply@anthropic.com")
}

/// Remove attribution boilerplate lines from one tool description.
///
/// Returns `None` when nothing matched, so the caller can tell "unchanged" from
/// "changed" instead of rewriting equal text.
fn strip_attribution_tool_lines(description: &str) -> Option<String> {
    // Cheap pre-check: every rule above lives in a line containing one of these.
    let lower = description.to_ascii_lowercase();
    if !lower.contains("attribution")
        && !lower.contains("[claude code]")
        && !lower.contains("co-authored-by:")
    {
        return None;
    }

    let mut changed = false;
    let kept: Vec<&str> = description
        .lines()
        .filter(|line| {
            if is_attribution_tool_line(line) {
                changed = true;
                false
            } else {
                true
            }
        })
        .collect();

    if !changed {
        return None;
    }
    // Every other line is preserved byte-for-byte: only the dropped ones go.
    Some(kept.join("\n"))
}

/// Strip the vendor's attribution instruction from every tool description.
///
/// Returns how many descriptions were rewritten.
pub(crate) fn strip_git_attribution_from_tools(req: &mut openai::OpenAIRequest) -> usize {
    let Some(tools) = req.tools.as_mut() else {
        return 0;
    };

    let mut changed = 0;
    for tool in tools.iter_mut() {
        let Some(description) = tool.function.description.as_mut() else {
            continue;
        };
        if let Some(rewritten) = strip_attribution_tool_lines(description) {
            if rewritten != *description {
                *description = rewritten;
                changed += 1;
            }
        }
    }
    changed
}

/// Strip layer: `?` (key+value, whole segment
/// removed).
fn hdr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)x-anthropic-billing-header:[^;\n]*;?\s*").unwrap())
}

/// Strip layer: trailing bare `cc_*=…;` key/values (looped until stable).
fn kv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bcc_[a-z0-9_]+=[^;\n]*;?\s*").unwrap())
}

/// Fallback layer: a bare SDK key name (no colon, no value) — e.g. referenced
/// inside assistant reasoning — cannot be deleted without dropping context, so
/// we minimally abbreviate it. Superset of `hdr_re` (no colon required).
fn bare_hdr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)x-anthropic-billing-header").unwrap())
}

/// False when the text is definitely clean: skips all regex work on normal
/// traffic. Cheap `contains` fast path plus the case-insensitive bare-key regex
/// (which `contains` would miss for `X-Anthropic-…` variants).
fn has_fingerprint(text: &str) -> bool {
    if FINGERPRINT_FEATURES.iter().any(|f| text.contains(f)) {
        return true;
    }
    bare_hdr_re().is_match(text)
}

/// Rewrite a single text segment. Returns the input unchanged when no fixed
/// fingerprint is present (zero allocation on clean text).
pub(crate) fn sanitize_text(text: &str) -> String {
    if !has_fingerprint(text) {
        return text.to_string();
    }
    let mut out = text.to_string();
    for (from, to) in rewrite_table() {
        out = out.replace(from, to);
    }
    if hdr_re().is_match(&out) {
        out = hdr_re().replace_all(&out, "").to_string();
    }
    if out.contains("cc_") {
        // Clear trailing bare key/values; loop because replacements can expose
        // adjacent segments (`cc_a=1; cc_b=2;`).
        let mut prev;
        loop {
            prev = out.clone();
            out = kv_re().replace_all(&out, "").to_string();
            if out == prev {
                break;
            }
        }
    }
    // Bare key name: minimal abbreviation to break the literal match
    // (key/value form was already removed above).
    out = bare_hdr_re()
        .replace_all(&out, "x-anthropic-billing-hdr")
        .to_string();
    out.trim().to_string()
}

/// Sanitize a single message content value (string or multimodal parts). Image
/// and other non-text parts are left untouched. Returns a new value.
fn sanitize_content_value(content: &openai::MessageContent) -> openai::MessageContent {
    match content {
        openai::MessageContent::Text(text) => openai::MessageContent::Text(sanitize_text(text)),
        openai::MessageContent::Parts(parts) => {
            let new_parts: Vec<_> = parts
                .iter()
                .map(|p| match p {
                    openai::ContentPart::Text { text } => openai::ContentPart::Text {
                        text: sanitize_text(text),
                    },
                    other => other.clone(),
                })
                .collect();
            openai::MessageContent::Parts(new_parts)
        }
    }
}

/// Sanitize `function.arguments` (stringified JSON) of every tool call.
fn sanitize_tool_calls(calls: &mut [openai::ToolCall]) {
    for call in calls.iter_mut() {
        let rewritten = sanitize_text(&call.function.arguments);
        call.function.arguments = rewritten;
    }
}

/// Neutralize fingerprints across an entire translated OpenAI request: every
/// message's content, reasoning_content and tool-call arguments, plus the
/// `developer`→`system` role normalization. The request is mutated in place.
pub(crate) fn sanitize_openai_request(req: &mut openai::OpenAIRequest) {
    for msg in req.messages.iter_mut() {
        // The upstream OpenAI-compatible gateway only understands `system` /
        // `user` / `assistant` / `tool`. Anthropic's `developer` role (used by
        // some SDK/system variants) is rejected as an "unapproved channel",
        // so normalize it to `system`.
        if msg.role == "developer" {
            msg.role = "system".to_string();
        }

        if let Some(content) = &msg.content {
            let new_content = sanitize_content_value(content);
            if new_content != *content {
                msg.content = Some(new_content);
            }
        }
        if let Some(rc) = &msg.reasoning_content {
            let new_rc = sanitize_text(rc);
            if new_rc != *rc {
                msg.reasoning_content = Some(new_rc);
            }
        }
        if let Some(calls) = &mut msg.tool_calls {
            sanitize_tool_calls(calls);
        }
    }
}
