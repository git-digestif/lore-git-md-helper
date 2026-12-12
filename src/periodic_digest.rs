//! Periodic (weekly/monthly) digest generation from daily digests.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use regex::Regex;

use crate::ai_backend::{Backend, is_mock, response_json};
use crate::audit::{MAX_ISSUES, audit_section};
use crate::summarize::normalize_headings;
use crate::trace::trace_digest_attempt;

const PERIODIC_DIGEST_AGENT: &str = include_str!("../prompts/git-periodic-digest.md");

const PERIODIC_DIGEST_AUDIT_AGENT: &str = include_str!("../prompts/git-periodic-digest-audit.md");

const PERIODIC_DIGEST_REVISE_AGENT: &str = include_str!("../prompts/git-periodic-digest-revise.md");

const PROJECT_CONTEXT: &str = include_str!("../prompts/git-project-context.md");

/// How often a draft is audited: as the editor wrote it, and again after each
/// repair of the items with findings.
const MAX_AUDIT_ROUNDS: usize = 5;

/// Granularity of the periodic digest.
#[derive(Clone, Copy)]
pub enum Granularity {
    Weekly,
    Monthly,
}

impl Granularity {
    pub fn label(self) -> &'static str {
        match self {
            Granularity::Weekly => "weekly",
            Granularity::Monthly => "monthly",
        }
    }
}

/// A single daily digest to include in the periodic rollup.
pub struct SubDigest {
    pub label: String,
    pub content: String,
}

/// What identifies a heading, whatever its decoration: `**Key developments:**`
/// and `Key developments` are the same.
fn heading_key(heading: &str) -> String {
    heading
        .trim()
        .trim_matches(['*', '`', '#'])
        .trim()
        .trim_end_matches([':', '.'])
        .trim()
        .to_lowercase()
}

/// The month and day that name a daily digest in the IDs of its items:
/// `1117` for `2026/11/17`.
fn day_code(label: &str) -> String {
    fn digits(part: Option<&str>, len: usize) -> Option<&str> {
        part.and_then(|part| part.get(..len))
            .filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    }
    let mut parts = label.split('/');
    match (
        digits(parts.next(), 4),
        digits(parts.next(), 2),
        digits(parts.next(), 2),
    ) {
        (Some(_), Some(month), Some(day)) => format!("{month}{day}"),
        _ => label.chars().filter(char::is_ascii_digit).collect(),
    }
}

fn item_id(label: &str, number: usize) -> String {
    format!("D{}.{number}", day_code(label))
}

/// Where an item of a daily digest sits in it.
struct ItemSpan {
    /// The index of its first line.
    first: usize,
    /// The length of the marker that its first line begins with: `### ` or
    /// `- `.
    marker: usize,
    /// The index after its last line: the first line of the next item or
    /// section.
    end: usize,
}

/// The items of a daily digest: every `###` heading and every bullet of
/// `## In brief`, with the lines that follow it.
fn daily_item_spans(md: &str) -> Vec<ItemSpan> {
    let mut spans: Vec<ItemSpan> = Vec::new();
    let mut open = false;
    let mut in_brief = false;
    let mut fenced = false;
    for (index, line) in md.lines().enumerate() {
        let fence = line.trim_start().starts_with("```");
        if !fence && !fenced {
            if let Some(heading) = line.strip_prefix("## ") {
                open = false;
                in_brief = heading_key(heading) == "in brief";
            } else if line.starts_with("# ") {
                open = false;
            } else if line.starts_with("### ") || (in_brief && line.starts_with("- ")) {
                let marker = if line.starts_with("### ") { 4 } else { 2 };
                spans.push(ItemSpan {
                    first: index,
                    marker,
                    end: index,
                });
                open = true;
            }
        }
        fenced ^= fence;
        if let Some(span) = spans.last_mut().filter(|_| open) {
            span.end = index + 1;
        }
    }
    spans
}

/// A daily digest as the editor sees it: every item begins with its ID, such
/// as `### [D1117.3] Title`.
fn tagged_daily_digest(label: &str, md: &str) -> String {
    let mut spans = daily_item_spans(md).into_iter().enumerate().peekable();
    let mut out = String::with_capacity(md.len());
    for (index, line) in md.split_inclusive('\n').enumerate() {
        match spans.next_if(|(_, span)| span.first == index) {
            Some((number, span)) => {
                let (lead, rest) = line.split_at(span.marker);
                out.push_str(&format!("{lead}[{}] {rest}", item_id(label, number + 1)));
            }
            None => out.push_str(line),
        }
    }
    out
}

/// An item of a daily digest, the evidence for the items of a periodic
/// digest that cite it.
struct DailyItem {
    id: String,
    /// The label of the daily digest.
    day: String,
    /// Its text, without the long-thread lines: those are figures that code
    /// wrote, not something that was said.
    text: String,
}

fn daily_items(digests: &[SubDigest]) -> Vec<DailyItem> {
    let mut items = Vec::new();
    for digest in digests {
        let lines: Vec<_> = digest.content.lines().collect();
        for (number, span) in daily_item_spans(&digest.content).iter().enumerate() {
            items.push(DailyItem {
                id: item_id(&digest.label, number + 1),
                day: digest.label.clone(),
                text: without_long_thread_lines(&lines[span.first..span.end].join("\n")),
            });
        }
    }
    items
}

/// The evidence for an item: the daily items it cites, each with its ID and
/// its day.
fn render_evidence(items: &[&DailyItem]) -> String {
    items
        .iter()
        .map(|item| format!("[{}] ({})\n{}\n", item.id, item.day, item.text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build the user message for the periodic digest prompt.
pub fn build_periodic_input(
    period_label: &str,
    granularity: Granularity,
    digests: &[SubDigest],
) -> String {
    let mut msg = format!(
        "Period: {period_label}\nGranularity: {}\nSub-period digests: {}\n\n",
        granularity.label(),
        digests.len(),
    );

    for d in digests {
        msg.push_str("---\n\n");
        msg.push_str(&format!("Date: {}\n\n", d.label));
        msg.push_str(&tagged_daily_digest(&d.label, &d.content));
        msg.push_str("\n\n");
    }

    msg
}

/// Output from periodic digest generation.
pub struct PeriodicDigestOutput {
    pub human: String,
    pub ai: String,
}

/// The sections of a periodic digest, in the order that the editor writes
/// them.
const SECTIONS: [&str; 3] = ["the period in brief", "key developments", "in brief"];

/// An item of a periodic digest as the editor wrote it: a `###` heading of
/// Key developments, or an entry of In brief, which is a bullet or a
/// paragraph.
struct DraftItem<'a> {
    /// The index of its first line.
    first: usize,
    /// The index after its last line.
    end: usize,
    /// What its first line begins with: `### `, `- ` or nothing.
    marker: &'a str,
    /// The rest of its first line.
    text: &'a str,
}

/// A periodic digest as the editor wrote it.
struct ScannedDraft<'a> {
    items: Vec<DraftItem<'a>>,
    /// The lines below the heading `## The period in brief`.
    overview: Option<Range<usize>>,
    /// What is wrong with the way its sections are laid out.
    issues: Vec<String>,
}

fn scan_draft(draft: &str) -> ScannedDraft<'_> {
    let mut items = Vec::new();
    let mut issues = Vec::new();
    let mut headings = Vec::new();
    let mut overview_heading = None;
    let mut section = None;
    let mut after_blank = true;
    let mut stray_text = false;
    for (index, line) in draft.lines().enumerate() {
        let text = line.trim();
        if let Some(heading) = line.strip_prefix("## ") {
            headings.push(index);
            let key = heading_key(heading);
            match SECTIONS.iter().position(|name| *name == key) {
                Some(position) if section.is_none_or(|current| position > current) => {
                    section = Some(position);
                    if position == 0 {
                        overview_heading = Some(index);
                    }
                }
                Some(_) => issues.push(format!(
                    "`{line}` comes out of order or twice; write the three sections once \
                     each, in this order"
                )),
                // `long_thread_issues` has a message of its own for this one.
                None if key == "long threads" => {}
                None => issues.push(format!(
                    "`{line}` is not one of the sections `## The period in brief`, \
                     `## Key developments` and `## In brief`"
                )),
            }
            after_blank = true;
            continue;
        }
        let item = match section {
            Some(1) => line.strip_prefix("### ").map(|rest| ("### ", rest)),
            Some(2) => match line.strip_prefix("- ") {
                Some(rest) => Some(("- ", rest)),
                // A paragraph is an item, but a line that only carries the
                // long-thread line of the item above it is not.
                None if after_blank && !text.is_empty() && !is_long_thread_note(text) => {
                    Some(("", line))
                }
                None => None,
            },
            _ => None,
        };
        match item {
            Some((marker, start)) => items.push(DraftItem {
                first: index,
                end: index + 1,
                marker,
                text: start,
            }),
            None if section == Some(1) && !text.is_empty() && items.is_empty() && !stray_text => {
                stray_text = true;
                issues.push(
                    "text under `## Key developments` before its first `###` item \
                     belongs to no item"
                        .to_string(),
                );
            }
            None => {}
        }
        after_blank = text.is_empty();
    }
    let total = draft.lines().count();
    let heading_after = |index: usize| {
        headings
            .iter()
            .copied()
            .find(|&heading| heading > index)
            .unwrap_or(total)
    };
    let next_firsts: Vec<_> = items.iter().skip(1).map(|item| item.first).collect();
    for (number, item) in items.iter_mut().enumerate() {
        let next_item = next_firsts.get(number).copied().unwrap_or(total);
        item.end = next_item.min(heading_after(item.first));
    }
    let overview = overview_heading.map(|heading| heading + 1..heading_after(heading));
    ScannedDraft {
        items,
        overview,
        issues,
    }
}

fn is_item_id(id: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    id.strip_prefix('D')
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(day, number)| digits(day) && digits(number))
}

/// The tag at the start of an item, such as `[D1117.3 D1119.1]`: the IDs of
/// the daily items that the item condenses, and the text after the tag.
fn split_item_tag(text: &str) -> Option<(Vec<&str>, &str)> {
    let (tag, rest) = text.trim_start().strip_prefix('[')?.split_once(']')?;
    let ids: Vec<_> = tag.split([' ', ',']).filter(|id| !id.is_empty()).collect();
    (!ids.is_empty() && ids.iter().all(|id| is_item_id(id))).then(|| (ids, rest.trim_start()))
}

/// The start of an item, to say which one a message is about.
fn snippet(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(48).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

/// What is wrong with the tags of the items: one that is missing or
/// malformed, and the ID of a daily item that does not exist.
fn tag_issues(items: &[DraftItem<'_>], known: &HashSet<&str>) -> Vec<String> {
    let mut issues = Vec::new();
    for item in items {
        match split_item_tag(item.text) {
            None => issues.push(format!(
                "`{}{}` does not begin with a tag; begin every item with the IDs of \
                 the daily items it condenses, such as `[D1117.3 D1119.1]`",
                item.marker,
                snippet(item.text),
            )),
            Some((ids, rest)) => {
                let name = snippet(rest);
                issues.extend(
                    ids.into_iter()
                        .filter(|id| !known.contains(*id))
                        .map(|id| format!("`{id}`, cited by `{name}`, is the ID of no daily item")),
                );
            }
        }
    }
    issues
}

/// What is wrong with the sections and the tags of a draft.
fn structure_issues(draft: &str, known: &HashSet<&str>) -> Vec<String> {
    let ScannedDraft {
        items, mut issues, ..
    } = scan_draft(draft);
    if items.is_empty() {
        issues.push(
            "the digest has no item; write the items of `## Key developments` as `###` headings"
                .to_string(),
        );
    }
    issues.extend(tag_issues(&items, known));
    issues
}

/// The draft as it is published, without the tags of its items.
fn strip_item_tags(draft: &str) -> String {
    let items = scan_draft(draft).items;
    let mut items = items.into_iter().peekable();
    let mut out = String::with_capacity(draft.len());
    for (index, line) in draft.split_inclusive('\n').enumerate() {
        let stripped = items.next_if(|item| item.first == index).and_then(|item| {
            let (_, rest) = split_item_tag(item.text)?;
            let ending = &line[line.trim_end_matches(['\r', '\n']).len()..];
            Some(format!("{}{rest}{ending}", item.marker))
        });
        out.push_str(stripped.as_deref().unwrap_or(line));
    }
    out
}

/// The period that a digest covers, and the daily digests it is written from.
struct Period<'a> {
    label: &'a str,
    granularity: Granularity,
    digests: &'a [SubDigest],
}

impl Period<'_> {
    /// What the auditor may rely on about the period as a whole, such as the
    /// number of days that have a daily digest.
    fn facts(&self) -> String {
        let days: Vec<_> = self
            .digests
            .iter()
            .map(|digest| digest.label.as_str())
            .collect();
        format!(
            "PERIOD FACTS:\nThis is the {} digest for {}. Daily digests exist for {} \
             days: {}.\n",
            self.granularity.label(),
            self.label,
            days.len(),
            days.join(", "),
        )
    }

    /// The name of the files that trace the digest of one mode.
    fn trace_label(&self, mode: &str) -> String {
        let last_day = self.label.rsplit(' ').next().unwrap_or(self.label);
        format!(
            "{}-{}-{mode}",
            self.granularity.label(),
            last_day.replace('/', "-")
        )
    }
}

/// What the auditor calls the item with the zero-based `number` in a draft.
fn location_of(number: usize) -> String {
    format!("P{:02}", number + 1)
}

/// An item of a draft as the auditor sees it.
struct ItemView<'a> {
    /// The daily items that the item cites.
    cited: Vec<&'a DailyItem>,
    /// Its lines with their numbers, without its tag and its long-thread
    /// line: those are not part of what is audited.
    excerpt: Vec<(usize, String)>,
}

fn item_views<'a>(
    lines: &[&str],
    items: &[DraftItem<'_>],
    daily: &'a [DailyItem],
) -> Result<Vec<ItemView<'a>>> {
    items
        .iter()
        .map(|item| {
            let (ids, rest) =
                split_item_tag(item.text).context("an item of the digest has no tag")?;
            let cited = daily
                .iter()
                .filter(|daily| ids.contains(&daily.id.as_str()))
                .collect();
            let first_line = format!("{}{rest}", item.marker);
            let excerpt = (item.first..item.end)
                .map(|index| {
                    let line = if index == item.first {
                        first_line.as_str()
                    } else {
                        lines[index]
                    };
                    (index + 1, without_long_thread_lines(line))
                })
                .collect();
            Ok(ItemView { cited, excerpt })
        })
        .collect()
}

/// What the auditor may rely on for the overview: the period's facts, and
/// the items with the days of the daily items that they cite.
fn overview_evidence(period: &Period<'_>, views: &[ItemView<'_>]) -> String {
    let mut evidence = format!("{}\nDIGEST ITEMS:\n\n", period.facts());
    for (number, view) in views.iter().enumerate() {
        let days: Vec<_> = view
            .cited
            .iter()
            .map(|daily| format!("{} on {}", daily.id, daily.day))
            .collect();
        let text: Vec<_> = view
            .excerpt
            .iter()
            .map(|(_, line)| line.as_str())
            .filter(|line| !line.trim().is_empty())
            .collect();
        evidence.push_str(&format!(
            "ITEM {} (cites {})\n{}\n\n",
            location_of(number),
            days.join(", "),
            text.join("\n"),
        ));
    }
    evidence
}

/// What the auditor finds wrong with a draft whose items are tagged: every
/// item against the daily items it cites, and the overview against the items
/// together with the days of the daily items that they cite.  `approved`
/// holds the items, by location, that the auditor found nothing to object to:
/// an item that has not changed since is not audited again, and one that
/// passes is added.
async fn audit_draft(
    draft: &str,
    daily: &[DailyItem],
    period: &Period<'_>,
    what: &str,
    backend: &Backend,
    trace_label: &str,
    approved: &mut HashMap<String, String>,
) -> Result<Vec<String>> {
    let lines: Vec<_> = draft.lines().collect();
    let scanned = scan_draft(draft);
    let views = item_views(&lines, &scanned.items, daily)?;
    let texts: Vec<_> = scanned
        .items
        .iter()
        .map(|item| lines[item.first..item.end].join("\n"))
        .collect();
    let unchanged: Vec<_> = texts
        .iter()
        .enumerate()
        .map(|(number, text)| approved.get(&location_of(number)) == Some(text))
        .collect();
    eprintln!(
        "[periodic] auditing {} of the {} items of the {what} ...",
        unchanged.iter().filter(|unchanged| !**unchanged).count(),
        scanned.items.len()
    );
    let mut issues = Vec::new();
    for (number, view) in views.iter().enumerate() {
        if unchanged[number] {
            continue;
        }
        let location = location_of(number);
        let excerpt: Vec<(usize, &str)> = view
            .excerpt
            .iter()
            .map(|(number, line)| (*number, line.as_str()))
            .collect();
        let found = audit_section(
            PERIODIC_DIGEST_AUDIT_AGENT,
            what,
            &location,
            &render_evidence(&view.cited),
            &excerpt,
            backend,
            trace_label,
        )
        .await?;
        if found.is_empty() {
            approved.insert(location, texts[number].clone());
        }
        issues.extend(found);
    }
    let overview = scanned
        .overview
        .filter(|range| range.clone().any(|index| !lines[index].trim().is_empty()));
    if let Some(range) = overview {
        let excerpt: Vec<_> = range.map(|index| (index + 1, lines[index])).collect();
        issues.extend(
            audit_section(
                PERIODIC_DIGEST_AUDIT_AGENT,
                what,
                "P00",
                &overview_evidence(period, &views),
                &excerpt,
                backend,
                trace_label,
            )
            .await?,
        );
    }
    Ok(issues)
}

/// What the reviser answers with for an item.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairedItem {
    ids: Vec<String>,
    title: String,
    body: String,
}

/// The repair that the reviser's `raw` answer states, with its text trimmed.
/// One without a body, or with a long-thread line, which only code writes,
/// is none.
fn repair_of(raw: &str) -> Result<RepairedItem> {
    let mut repaired: RepairedItem = serde_json::from_str(response_json(raw)?).context(
        "a repair is a JSON object with the array `ids` and the strings `title` and `body`",
    )?;
    repaired.title = repaired.title.trim().to_string();
    repaired.body = repaired.body.trim().to_string();
    anyhow::ensure!(!repaired.body.is_empty(), "a repair needs a body");
    anyhow::ensure!(
        long_thread_lines(&repaired.body).next().is_none(),
        "never write a long-thread line"
    );
    Ok(repaired)
}

/// The repair in the reviser's `raw` answer, if it is one that can replace
/// `item`.  Its IDs are in the order of the daily items, and the body of an
/// In brief item does not repeat the bold topic that code writes.
fn parse_repair(raw: &str, item: &DraftItem<'_>, daily: &[DailyItem]) -> Result<RepairedItem> {
    let mut repaired = repair_of(raw)?;
    anyhow::ensure!(
        !repaired.title.is_empty() && !repaired.title.contains('\n'),
        "a repair needs a title on one line"
    );
    anyhow::ensure!(
        item.marker == "### " || !repaired.body.contains('\n'),
        "the body of an In brief item is a single line"
    );
    if item.marker != "### "
        && let Some((topic, rest)) = repaired
            .body
            .strip_prefix("**")
            .and_then(|body| body.split_once("** -- "))
        && !topic.contains('*')
    {
        repaired.body = rest.to_string();
    }
    anyhow::ensure!(
        !repaired.ids.is_empty(),
        "a repair cites at least one daily item"
    );
    let position = |id: &str| daily.iter().position(|daily| daily.id == id);
    if let Some(unknown) = repaired.ids.iter().find(|id| position(id).is_none()) {
        anyhow::bail!("`{unknown}` is the ID of no daily item");
    }
    repaired.ids.sort_by_key(|id| position(id));
    repaired.ids.dedup();
    Ok(repaired)
}

/// The text of the overview in the reviser's `raw` answer.
fn parse_overview_repair(raw: &str) -> Result<String> {
    Ok(repair_of(raw)?.body)
}

/// The lines of `item`, whose current lines are `old`, once it is repaired:
/// the tag, the text that the reviser wrote, and the long-thread line that
/// the item had, which only code writes.
fn render_repaired_item(item: &DraftItem<'_>, old: &[&str], repaired: &RepairedItem) -> String {
    let tag = format!("[{}]", repaired.ids.join(" "));
    let note = old.iter().find_map(|line| long_thread_lines(line).next());
    let mut out = if item.marker == "### " {
        let mut out = format!("### {tag} {}\n", repaired.title);
        if let Some(note) = note {
            out.push_str(&format!("{note}\n"));
        }
        out.push_str(&format!("\n{}\n", repaired.body));
        out
    } else {
        let note = note.map(|note| format!(" {note}")).unwrap_or_default();
        format!(
            "{}{tag} **{}** -- {}{note}\n",
            item.marker, repaired.title, repaired.body
        )
    };
    if old.last().is_some_and(|line| line.trim().is_empty()) {
        out.push('\n');
    }
    out
}

/// What the reviser answers `request` with, asked again once if `parse`
/// accepts nothing of the answer.
async fn ask_reviser<T>(
    request: &str,
    parse: impl Fn(&str) -> Result<T>,
    location: &str,
    what: &str,
    backend: &Backend,
    trace_label: &str,
) -> Result<T> {
    let label = format!("{trace_label}-revise-{location}");
    let mut correction = String::new();
    for attempt in 1..=2 {
        let prompt = format!("{request}{correction}");
        trace_digest_attempt(&label, attempt, "input.txt", &prompt)?;
        let raw = backend
            .chat_with_options(PERIODIC_DIGEST_REVISE_AGENT, &prompt, Some(0.0))
            .await
            .with_context(|| format!("{what} repair failed for {location}"))?;
        trace_digest_attempt(&label, attempt, "output.txt", &raw)?;
        match parse(&raw) {
            Ok(repaired) => return Ok(repaired),
            Err(err) if attempt == 1 => {
                eprintln!("[periodic] repair of {location} rejected: {err:#}");
                correction = format!(
                    "\n\nThe previous answer was rejected: {err:#}\n\
                     Return only the requested JSON object."
                );
            }
            Err(err) => return Err(err.context(format!("{what} repair of {location} rejected"))),
        }
    }
    unreachable!("the bounded repair loop always returns")
}

/// The draft with its overview repaired, as the findings `found` ask for.
/// The reviser sees the period's facts and the items, as the auditor does,
/// and the overview may only summarize them.
async fn repair_overview(
    draft: &str,
    found: &[&str],
    daily: &[DailyItem],
    period: &Period<'_>,
    what: &str,
    backend: &Backend,
    trace_label: &str,
) -> Result<String> {
    let lines: Vec<_> = draft.lines().collect();
    let scanned = scan_draft(draft);
    let range = scanned
        .overview
        .context("the draft has no overview to repair")?;
    let views = item_views(&lines, &scanned.items, daily)?;
    let request = format!(
        "REPAIR ITEM P00, the opening overview\n\nEVIDENCE:\n\n{}\n---\n\n\
         FINDINGS TO ADDRESS:\n{}\n\nEXISTING ITEM:\n\n{}",
        overview_evidence(period, &views),
        found.join("\n"),
        lines[range.clone()].join("\n").trim(),
    );
    let body = ask_reviser(
        &request,
        parse_overview_repair,
        "P00",
        what,
        backend,
        trace_label,
    )
    .await?;
    let mut out = String::with_capacity(draft.len());
    for line in &lines[..range.start] {
        out.push_str(&format!("{line}\n"));
    }
    out.push_str(&format!("\n{body}\n\n"));
    for line in &lines[range.end..] {
        out.push_str(&format!("{line}\n"));
    }
    Ok(out)
}

/// The draft with the items repaired that the auditor found fault with, and
/// then the overview.  The reviser sees all the daily items of the period and
/// not only the ones that an item cites: a finding can be that the item
/// states a fact of a daily item that it does not cite.
async fn repair_draft(
    draft: &str,
    findings: &[String],
    daily: &[DailyItem],
    period: &Period<'_>,
    what: &str,
    backend: &Backend,
    trace_label: &str,
) -> Result<String> {
    let lines: Vec<_> = draft.lines().collect();
    let scanned = scan_draft(draft);
    let evidence = render_evidence(&daily.iter().collect::<Vec<_>>());
    let mut out = String::with_capacity(draft.len());
    let mut cursor = 0;
    for (number, item) in scanned.items.iter().enumerate() {
        let location = location_of(number);
        let found: Vec<_> = findings
            .iter()
            .filter(|finding| finding.starts_with(&format!("{location}: ")))
            .map(String::as_str)
            .collect();
        if found.is_empty() {
            continue;
        }
        let kind = if item.marker == "### " {
            "a Key developments item: a `###` heading and a paragraph"
        } else {
            "an In brief item: one paragraph that opens with its topic in bold"
        };
        let existing = without_long_thread_lines(&lines[item.first..item.end].join("\n"));
        let request = format!(
            "REPAIR ITEM {location}, {kind}\n\nDAILY ITEMS OF THE PERIOD:\n\n{evidence}\n---\n\n\
             FINDINGS TO ADDRESS:\n{}\n\nEXISTING ITEM:\n\n{existing}",
            found.join("\n"),
        );
        let repaired = ask_reviser(
            &request,
            |raw| parse_repair(raw, item, daily),
            &location,
            what,
            backend,
            trace_label,
        )
        .await?;
        for line in &lines[cursor..item.first] {
            out.push_str(&format!("{line}\n"));
        }
        out.push_str(&render_repaired_item(
            item,
            &lines[item.first..item.end],
            &repaired,
        ));
        cursor = item.end;
    }
    for line in &lines[cursor..] {
        out.push_str(&format!("{line}\n"));
    }
    let overview: Vec<_> = findings
        .iter()
        .filter(|finding| finding.starts_with("P00: "))
        .map(String::as_str)
        .collect();
    if overview.is_empty() {
        return Ok(out);
    }
    repair_overview(&out, &overview, daily, period, what, backend, trace_label).await
}

/// The lines that mark a long thread, such as
/// `*Long thread: 77 replies so far from 6 participants over 56 days.*`.
fn long_thread_line() -> &'static Regex {
    static LINE: OnceLock<Regex> = OnceLock::new();
    LINE.get_or_init(|| Regex::new(r"\*Long thread[^*\n]*\*").unwrap())
}

fn long_thread_lines(md: &str) -> impl Iterator<Item = &str> {
    long_thread_line().find_iter(md).map(|found| found.as_str())
}

/// What a long-thread line states for a whole period: its text up to the
/// semicolon that introduces the figure for a single day.
fn long_thread_key(line: &str) -> &str {
    let text = line.trim_matches('*');
    text.split(';')
        .next()
        .unwrap_or(text)
        .trim()
        .trim_end_matches('.')
}

/// The long-thread lines of the sub-period digests, by what they state.
fn known_long_thread_keys(digests: &[SubDigest]) -> HashSet<&str> {
    digests
        .iter()
        .flat_map(|digest| long_thread_lines(&digest.content))
        .map(long_thread_key)
        .collect()
}

fn is_long_threads_heading(heading: &str) -> bool {
    heading_key(heading) == "long threads"
}

/// Whether `text` is nothing but a long-thread line.
fn is_long_thread_note(text: &str) -> bool {
    long_thread_line()
        .find(text)
        .is_some_and(|found| found.as_str() == text)
}

/// What is wrong with the way a periodic digest treats long threads.
/// Their lines are code's figures, so the editor may only copy them from
/// a sub-period digest, and no section gathers the long threads.
fn long_thread_issues(digest: &str, digests: &[SubDigest]) -> Vec<String> {
    let known = known_long_thread_keys(digests);
    let mut issues: Vec<_> = long_thread_lines(digest)
        .filter(|line| !known.contains(long_thread_key(line)))
        .map(|line| {
            format!(
                "`{line}` is not a line of any sub-period digest; copy such \
                 lines exactly and never write one yourself"
            )
        })
        .collect();
    if digest
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .any(is_long_threads_heading)
    {
        issues.push(
            "there is no `## Long threads` section; put the line of a long \
             thread under its own item instead"
                .to_string(),
        );
    }
    issues
}

/// `text` without its long-thread lines.
fn without_long_thread_lines(text: &str) -> String {
    let kept = long_thread_line().replace_all(text, "");
    let lines: Vec<_> = kept.lines().map(str::trim_end).collect();
    collapse_blank_lines(lines.join("\n").trim())
}

/// `text` with every run of blank lines closed up to one.
fn collapse_blank_lines(text: &str) -> String {
    static BLANKS: OnceLock<Regex> = OnceLock::new();
    let blanks = BLANKS.get_or_init(|| Regex::new(r"\n{3,}").unwrap());
    blanks.replace_all(text, "\n\n").into_owned()
}

/// The digest without the long-thread lines that no sub-period digest
/// has, so that an invented figure is never published.
fn without_invented_long_thread_lines(digest: &str, digests: &[SubDigest]) -> String {
    let known = known_long_thread_keys(digests);
    let kept = long_thread_line().replace_all(digest, |found: &regex::Captures| {
        let text = found[0].to_string();
        if known.contains(long_thread_key(&text)) {
            text
        } else {
            String::new()
        }
    });
    collapse_blank_lines(&kept)
}

/// One mode's digest.  A draft whose items are not tagged properly, or that
/// does not treat long threads as described above, is written again once.
/// If the second draft is not tagged properly either, there is no digest; if
/// it only has long-thread lines that were not copied, it is published
/// without them.  The auditor then compares every item of the accepted draft
/// with the daily items it cites.  A reviser repairs the items with findings,
/// with all the daily items of the period in view, and then the overview if
/// it has findings, and the auditor looks at the repaired parts again.  A
/// draft that still has findings after `MAX_AUDIT_ROUNDS` audits is no
/// digest either.
async fn generate_mode(
    mode: &str,
    system: &str,
    user_msg: &str,
    period: &Period<'_>,
    backend: &Backend,
    clean: fn(&str) -> String,
) -> Result<String> {
    let label = period.granularity.label();
    let daily = daily_items(period.digests);
    let known: HashSet<_> = daily.iter().map(|item| item.id.as_str()).collect();
    let issues_of = |draft: &str| {
        let mut issues = structure_issues(draft, &known);
        issues.extend(long_thread_issues(draft, period.digests));
        issues.truncate(MAX_ISSUES);
        issues
    };
    let prompt = format!("Mode: {mode}\n\n{user_msg}");
    let chat = |prompt: String| async move {
        let draft = backend
            .chat_with_options(system, &prompt, Some(0.0))
            .await
            .with_context(|| format!("{label} digest ({mode}) failed"))?;
        anyhow::Ok(clean(&draft))
    };
    let mut draft = chat(prompt.clone()).await?;
    if is_mock(backend) {
        return Ok(draft);
    }
    let issues = issues_of(&draft);
    if !issues.is_empty() {
        eprintln!(
            "[periodic] {label} digest ({mode}) rejected: {}",
            issues.join("; ")
        );
        let findings: String = issues.iter().map(|issue| format!("- {issue}\n")).collect();
        draft = chat(format!(
            "{prompt}\n\nYour previous draft was rejected:\n{findings}\
             Write the whole digest again and fix every point."
        ))
        .await?;
        let issues = issues_of(&draft);
        if !issues.is_empty() {
            let structure = structure_issues(&draft, &known);
            anyhow::ensure!(
                structure.is_empty(),
                "{label} digest ({mode}) rejected again: {}",
                structure.join("; ")
            );
            eprintln!(
                "[periodic] {label} digest ({mode}) rejected again: {}; publishing it \
                 without the long-thread lines that no sub-period digest has",
                issues.join("; ")
            );
            draft = without_invented_long_thread_lines(&draft, period.digests);
        }
    }

    let trace_label = period.trace_label(mode);
    let what = format!("{label} digest ({mode})");
    let mut approved = HashMap::new();
    let mut findings = Vec::new();
    for round in 1..=MAX_AUDIT_ROUNDS {
        trace_digest_attempt(&trace_label, round, "audited-draft.md", &draft)?;
        let round_label = format!("{trace_label}-{round}");
        findings = audit_draft(
            &draft,
            &daily,
            period,
            &what,
            backend,
            &round_label,
            &mut approved,
        )
        .await?;
        if findings.is_empty() {
            return Ok(strip_item_tags(&draft));
        }
        trace_digest_attempt(
            &trace_label,
            round,
            "audit-issues.txt",
            &findings.join("\n"),
        )?;
        if round == MAX_AUDIT_ROUNDS {
            break;
        }
        eprintln!(
            "[periodic] the audit of the {what} has {} findings in round {round}; repairing",
            findings.len()
        );
        draft = repair_draft(
            &draft,
            &findings,
            &daily,
            period,
            &what,
            backend,
            &round_label,
        )
        .await?;
    }
    anyhow::bail!("{what} failed the factual audit:\n{}", findings.join("\n"))
}

/// Generate a periodic digest from sub-period digests.  Both modes are
/// always tried, so that a failure reports what is wrong with each of them.
pub async fn generate_periodic_digest(
    period_label: &str,
    granularity: Granularity,
    digests: &[SubDigest],
    backend: &Backend,
) -> Result<PeriodicDigestOutput> {
    let system = format!("{PERIODIC_DIGEST_AGENT}\n\n{PROJECT_CONTEXT}");
    let user_msg = build_periodic_input(period_label, granularity, digests);

    eprintln!(
        "[periodic] generating {} digest for {period_label} ({} daily digests) ...",
        granularity.label(),
        digests.len(),
    );

    let period = Period {
        label: period_label,
        granularity,
        digests,
    };
    let human = generate_mode(
        "human",
        &system,
        &user_msg,
        &period,
        backend,
        normalize_headings,
    )
    .await;
    let ai = generate_mode("ai", &system, &user_msg, &period, backend, str::to_string).await;

    match (human, ai) {
        (Ok(human), Ok(ai)) => Ok(PeriodicDigestOutput { human, ai }),
        (human, ai) => {
            let failures: Vec<_> = [human.err(), ai.err()]
                .into_iter()
                .flatten()
                .map(|err| format!("{err:#}"))
                .collect();
            anyhow::bail!("{}", failures.join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_periodic_input_structure() {
        let digests = vec![
            SubDigest {
                label: "2025/01/06".into(),
                content: "Monday digest".into(),
            },
            SubDigest {
                label: "2025/01/07".into(),
                content: "Tuesday digest".into(),
            },
        ];
        let input = build_periodic_input("2025/01/06 -- 2025/01/12", Granularity::Weekly, &digests);
        assert!(input.contains("Period: 2025/01/06 -- 2025/01/12"));
        assert!(input.contains("Granularity: weekly"));
        assert!(input.contains("Sub-period digests: 2"));
        assert!(input.contains("Date: 2025/01/06"));
        assert!(input.contains("Monday digest"));
        assert!(input.contains("Date: 2025/01/07"));
        assert!(input.contains("Tuesday digest"));
    }

    #[test]
    fn test_build_periodic_input_monthly() {
        let digests = vec![SubDigest {
            label: "2025/01/06 -- 2025/01/12".into(),
            content: "Week 1 summary".into(),
        }];
        let input = build_periodic_input("2025/01", Granularity::Monthly, &digests);
        assert!(input.contains("Granularity: monthly"));
        assert!(input.contains("Sub-period digests: 1"));
    }

    #[tokio::test]
    async fn test_generate_periodic_digest_with_mock() {
        let backend = Backend::Mock { nth_word: 3 };
        let digests = vec![
            SubDigest {
                label: "2025/01/06".into(),
                content: "alpha beta gamma delta epsilon".into(),
            },
            SubDigest {
                label: "2025/01/07".into(),
                content: "one two three four five six".into(),
            },
        ];
        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &digests,
            &backend,
        )
        .await
        .unwrap();
        assert!(!output.human.is_empty());
        assert!(!output.ai.is_empty());
    }

    const LONG_THREAD_LINE: &str =
        "*Long thread: 31 replies so far from 4 participants over 32 days.*";

    /// One daily digest that marks a thread as long.
    fn a_day_with_a_long_thread() -> Vec<SubDigest> {
        vec![SubDigest {
            label: "2025/01/06".into(),
            content: "## Notable threads\n\n### fetch: shallow remotes\n\n\
                      *Long thread: 31 replies so far from 4 participants \
                      over 32 days; 1 message that day.*\n\nPosted v10.\n"
                .into(),
        }]
    }

    fn a_period_with_the_line_on_its_item() -> String {
        format!(
            "## The period in brief\n\nText.\n\n## Key developments\n\n\
             ### [D0106.1] fetch: shallow remotes\n\n{LONG_THREAD_LINE}\n\nPosted v10.\n"
        )
    }

    #[test]
    fn test_long_thread_lines_are_copied() {
        let digests = a_day_with_a_long_thread();
        let digest = a_period_with_the_line_on_its_item();
        assert!(long_thread_issues(&digest, &digests).is_empty());

        // A figure the editor changed or wrote itself.
        let changed = digest.replace("31 replies", "33 replies");
        let issues = long_thread_issues(&changed, &digests);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("33 replies"));
    }

    #[test]
    fn test_long_threads_have_no_section_of_their_own() {
        let digests = a_day_with_a_long_thread();
        let gathered = format!(
            "## Long threads\n\n### fetch: shallow remotes\n\n{LONG_THREAD_LINE}\n\n\
             Posted v10.\n\n## The period in brief\n\nText.\n"
        );
        let issues = long_thread_issues(&gathered, &digests);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("no `## Long threads` section"));
    }

    /// An editor that answers the requests for a digest with `editor(user
    /// message)`, an auditor that answers the requests for an audit with
    /// `auditor(user message)`, a reviser that answers the requests for a
    /// repair with `reviser(user message)`, and the backend that talks to
    /// them.
    async fn an_editor_auditor_and_reviser(
        editor: impl Fn(&str) -> String + Send + Sync + 'static,
        auditor: impl Fn(&str) -> String + Send + Sync + 'static,
        reviser: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> (wiremock::MockServer, Backend) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(move |request: &wiremock::Request| {
                let reply = if is_audit(request) {
                    auditor(&user_message(request))
                } else if is_revise(request) {
                    reviser(&user_message(request))
                } else {
                    editor(&user_message(request))
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": reply}}]
                }))
            })
            .mount(&server)
            .await;
        let backend = Backend::Api {
            api_url: server.uri(),
            model: "test".into(),
            token: None,
        };
        (server, backend)
    }

    /// An editor and an auditor, and no reviser to ask.
    async fn an_editor_and_auditor(
        editor: impl Fn(&str) -> String + Send + Sync + 'static,
        auditor: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> (wiremock::MockServer, Backend) {
        an_editor_auditor_and_reviser(editor, auditor, |_| "no repair expected".to_string()).await
    }

    /// An editor, and an auditor that finds nothing to object to.
    async fn an_editor(
        editor: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> (wiremock::MockServer, Backend) {
        an_editor_and_auditor(editor, |_| "OK".to_string()).await
    }

    fn message(request: &wiremock::Request, index: usize) -> String {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        body["messages"][index]["content"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn user_message(request: &wiremock::Request) -> String {
        message(request, 1)
    }

    fn is_audit(request: &wiremock::Request) -> bool {
        message(request, 0) == PERIODIC_DIGEST_AUDIT_AGENT
    }

    fn is_revise(request: &wiremock::Request) -> bool {
        message(request, 0) == PERIODIC_DIGEST_REVISE_AGENT
    }

    /// What a reviser answers with.
    fn a_repair(ids: &[&str], title: &str, body: &str) -> String {
        serde_json::json!({"ids": ids, "title": title, "body": body}).to_string()
    }

    /// The `LNNNN` ID of the line of the excerpt in an audit request that
    /// contains `text`.
    fn line_id(user: &str, text: &str) -> String {
        let excerpt = user.split("DRAFT EXCERPT TO AUDIT").nth(1).unwrap();
        let line = excerpt.lines().find(|line| line.contains(text)).unwrap();
        line.split(' ').next().unwrap().to_string()
    }

    #[tokio::test]
    async fn test_a_digest_with_an_invented_line_is_written_again_then_cleaned() {
        let copied = a_period_with_the_line_on_its_item();
        let invented = copied.replace("31 replies", "99 replies");
        let (server, backend) = an_editor(move |user| {
            // The human digest is right at the second try, the AI one never.
            if user.starts_with("Mode: human") && user.contains("was rejected") {
                copied.clone()
            } else {
                invented.clone()
            }
        })
        .await;

        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &a_day_with_a_long_thread(),
            &backend,
        )
        .await
        .unwrap();

        assert!(output.human.contains(LONG_THREAD_LINE));
        assert!(!output.ai.contains("99 replies"));
        assert!(
            output
                .ai
                .contains("### fetch: shallow remotes\n\nPosted v10.")
        );
        let requests = server.received_requests().await.unwrap();
        let drafts = requests.iter().filter(|request| !is_audit(request));
        assert_eq!(drafts.count(), 4, "each mode is asked twice");
    }

    #[tokio::test]
    async fn test_an_untagged_digest_is_written_again_and_published_without_tags() {
        let tagged = a_period_with_the_line_on_its_item();
        let untagged = tagged.replace("[D0106.1] ", "");
        let (server, backend) = an_editor(move |user| {
            if user.contains("was rejected") {
                tagged.clone()
            } else {
                untagged.clone()
            }
        })
        .await;

        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &a_day_with_a_long_thread(),
            &backend,
        )
        .await
        .unwrap();

        for digest in [&output.human, &output.ai] {
            assert!(digest.contains("### fetch: shallow remotes\n"), "{digest}");
            assert!(!digest.contains("[D0106.1]"), "{digest}");
        }
        let requests = server.received_requests().await.unwrap();
        let drafts = requests.iter().filter(|request| !is_audit(request));
        assert_eq!(drafts.count(), 4, "each mode is asked twice");
        assert!(
            requests
                .iter()
                .any(|request| { user_message(request).contains("does not begin with a tag") })
        );
    }

    #[tokio::test]
    async fn test_a_digest_that_stays_untagged_is_an_error() {
        let untagged = a_period_with_the_line_on_its_item().replace("[D0106.1] ", "");
        let (server, backend) = an_editor(move |_| untagged.clone()).await;

        let result = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &a_day_with_a_long_thread(),
            &backend,
        )
        .await;

        let Err(err) = result else {
            panic!("a digest without tags was published");
        };
        assert!(format!("{err:#}").contains("does not begin with a tag"));
        let requests = server.received_requests().await.unwrap();
        assert!(
            !requests.iter().any(is_audit),
            "a draft without tags is not audited"
        );
    }

    /// Two days of daily digests: a thread on both, and two bullets on the
    /// second.
    fn two_days() -> Vec<SubDigest> {
        vec![
            SubDigest {
                label: "2025/01/06".into(),
                content: "## Notable threads\n\n### Alpha series\n\n\
                          Alice posted v1 of the alpha series.\n"
                    .into(),
            },
            SubDigest {
                label: "2025/01/07".into(),
                content: format!(
                    "## Notable threads\n\n### Alpha series\n\n{LONG_THREAD_LINE}\n\n\
                     Bob reviewed the alpha series.\n\n## In brief\n\n\
                     - Carol fixed a typo.\n- Dan fixed a comment.\n"
                ),
            },
        ]
    }

    /// A digest of those two days: the first item cites both, the second
    /// the bullet.
    fn a_digest_of_two_days() -> String {
        format!(
            "## The period in brief\n\nAlice's alpha series was reviewed.\n\n\
             ## Key developments\n\n### [D0106.1 D0107.1] Alpha series reviewed\n\n\
             Alice posted v1 of the alpha series and Bob reviewed it.\n{LONG_THREAD_LINE}\n\n\
             ## In brief\n\n[D0107.2] **Typo** -- Carol fixed a typo.\n"
        )
    }

    #[tokio::test]
    async fn test_every_item_is_audited_against_the_daily_items_it_cites() {
        let digest = a_digest_of_two_days();
        let (server, backend) =
            an_editor_and_auditor(move |_| digest.clone(), |_| "OK".to_string()).await;

        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &two_days(),
            &backend,
        )
        .await
        .unwrap();

        assert!(!output.human.contains("[D0"), "{}", output.human);
        let requests = server.received_requests().await.unwrap();
        let audits: Vec<_> = requests
            .iter()
            .filter(|request| is_audit(request))
            .map(user_message)
            .collect();
        assert_eq!(audits.len(), 6, "two items and the overview, in each mode");
        let (first, second, overview) = (&audits[0], &audits[1], &audits[2]);

        assert!(first.contains("AUDIT LOCATION: P01"));
        assert!(first.contains(
            "[D0106.1] (2025/01/06)\n### Alpha series\n\nAlice posted v1 of the alpha series.\n"
        ));
        assert!(first.contains(
            "[D0107.1] (2025/01/07)\n### Alpha series\n\nBob reviewed the alpha series.\n"
        ));
        assert!(!first.contains("Carol"), "the bullet is not cited");
        let excerpt = first.split("DRAFT EXCERPT TO AUDIT").nth(1).unwrap();
        assert!(excerpt.contains("L0007 ### Alpha series reviewed\n"));
        assert!(excerpt.contains("L0009 Alice posted v1 of the alpha series and Bob reviewed it."));
        assert!(!excerpt.contains("[D0"), "the tag is not audited");

        assert!(second.contains("AUDIT LOCATION: P02"));
        assert!(second.contains("[D0107.2] (2025/01/07)\n- Carol fixed a typo."));
        assert!(!second.contains("Alice"));
        let excerpt = second.split("DRAFT EXCERPT TO AUDIT").nth(1).unwrap();
        assert!(excerpt.contains("L0014 **Typo** -- Carol fixed a typo."));
        assert!(!excerpt.contains("[D0"), "the tag is not audited");

        assert!(overview.contains("AUDIT LOCATION: P00"));
        assert!(overview.contains("Daily digests exist for 2 days: 2025/01/06, 2025/01/07."));
        assert!(overview.contains("ITEM P01 (cites D0106.1 on 2025/01/06, D0107.1 on 2025/01/07)"));
        assert!(overview.contains("L0003 Alice's alpha series was reviewed."));
        assert!(audits.iter().all(|audit| !audit.contains("Long thread")));
    }

    #[tokio::test]
    async fn test_both_modes_are_tried_before_a_failure_is_reported() {
        let digest = a_digest_of_two_days();
        let (server, backend) = an_editor_auditor_and_reviser(
            move |_| digest.clone(),
            |user| {
                if user.contains("AUDIT LOCATION: P01") {
                    let line = line_id(user, "Alice posted");
                    format!("- P01 ||| {line} ||| Alice did not review it; Bob did.")
                } else {
                    "OK".to_string()
                }
            },
            |_| {
                a_repair(
                    &["D0106.1", "D0107.1"],
                    "Alpha series reviewed",
                    "Alice posted v1 of the alpha series and Bob reviewed it.",
                )
            },
        )
        .await;

        let result = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &two_days(),
            &backend,
        )
        .await;

        let Err(err) = result else {
            panic!("a digest with findings was published");
        };
        let message = format!("{err:#}");
        assert!(message.contains("weekly digest (human) failed the factual audit"));
        assert!(message.contains("weekly digest (ai) failed the factual audit"));
        let requests = server.received_requests().await.unwrap();
        let drafts = requests
            .iter()
            .filter(|request| !is_audit(request) && !is_revise(request));
        assert_eq!(drafts.count(), 2, "the AI digest is written, too");
    }

    #[tokio::test]
    async fn test_an_item_with_findings_is_repaired_and_audited_again() {
        let draft = format!(
            "## The period in brief\n\nAlice's alpha series was reviewed.\n\n\
             ## Key developments\n\n### [D0106.1 D0107.1] Alpha series reviewed\n\n\
             Alice posted v1 of the alpha series and Bob reviewed it.\n{LONG_THREAD_LINE}\n\n\
             ## In brief\n\n[D0107.2] **Typo** -- Carol fixed every typo. {LONG_THREAD_LINE}\n\n\
             [D0107.3] **Comment** -- Dan fixed a comment.\n"
        );
        let (server, backend) = an_editor_auditor_and_reviser(
            move |_| draft.clone(),
            |user| {
                if user.contains("AUDIT LOCATION: P01") && user.contains("series and Bob reviewed")
                {
                    let line = line_id(user, "Alice posted");
                    format!("- P01 ||| {line} ||| Alice did not review it; Bob did.")
                } else if user.contains("AUDIT LOCATION: P02") && user.contains("every typo") {
                    let line = line_id(user, "Carol fixed");
                    format!("- P02 ||| {line} ||| Carol fixed one typo, not every one.")
                } else {
                    "OK".to_string()
                }
            },
            |user| {
                if user.contains("REPAIR ITEM P01") {
                    a_repair(
                        &["D0107.2", "D0107.1", "D0106.1"],
                        "Alpha series reviewed",
                        "Alice posted v1 of the alpha series; Bob reviewed it.",
                    )
                } else {
                    // The reviser repeats the topic in the body, as it
                    // sometimes does.
                    a_repair(&["D0107.2"], "Typo", "**Typo** -- Carol fixed a typo.")
                }
            },
        )
        .await;

        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &two_days(),
            &backend,
        )
        .await
        .unwrap();

        // The long-thread line stays with each item, and the tags go.
        assert_eq!(
            output.ai,
            format!(
                "## The period in brief\n\nAlice's alpha series was reviewed.\n\n\
                 ## Key developments\n\n### Alpha series reviewed\n{LONG_THREAD_LINE}\n\n\
                 Alice posted v1 of the alpha series; Bob reviewed it.\n\n\
                 ## In brief\n\n**Typo** -- Carol fixed a typo. {LONG_THREAD_LINE}\n\n\
                 **Comment** -- Dan fixed a comment.\n"
            )
        );

        let requests = server.received_requests().await.unwrap();
        let repairs: Vec<_> = requests
            .iter()
            .filter(|request| is_revise(request))
            .map(user_message)
            .collect();
        assert_eq!(repairs.len(), 4, "two items in each mode");
        let first = &repairs[0];
        assert!(first.contains("REPAIR ITEM P01, a Key developments item"));
        for daily in [
            "[D0106.1] (2025/01/06)\n### Alpha series\n\nAlice posted v1 of the alpha series.\n",
            "[D0107.1] (2025/01/07)\n### Alpha series\n\nBob reviewed the alpha series.\n",
            "[D0107.3] (2025/01/07)\n- Dan fixed a comment.",
        ] {
            assert!(first.contains(daily), "all the daily items: {daily}");
        }
        assert!(first.contains(
            "FINDINGS TO ADDRESS:\nP01: line 9 `Alice posted v1 of the alpha series and Bob \
             reviewed it.` -- Alice did not review it; Bob did."
        ));
        assert!(first.contains(
            "EXISTING ITEM:\n\n### [D0106.1 D0107.1] Alpha series reviewed\n\n\
             Alice posted v1 of the alpha series and Bob reviewed it."
        ));
        assert!(!first.contains("Long thread"));
        assert!(repairs[1].contains("REPAIR ITEM P02, an In brief item"));

        let audits: Vec<_> = requests
            .iter()
            .filter(|request| is_audit(request))
            .map(user_message)
            .collect();
        let audits_of = |location: &str| -> Vec<&String> {
            let marker = format!("AUDIT LOCATION: {location}\n");
            audits.iter().filter(|a| a.contains(&marker)).collect()
        };
        let p01 = audits_of("P01");
        assert_eq!(p01.len(), 4, "two rounds in each mode");
        assert!(!p01[0].contains("Carol"));
        assert!(
            p01[1].contains("[D0107.2] (2025/01/07)\n- Carol fixed a typo."),
            "the repair cites another daily item, which the auditor then sees"
        );
        assert_eq!(audits_of("P02").len(), 4);
        assert_eq!(
            audits_of("P03").len(),
            2,
            "an item that passed is not audited again"
        );
        assert_eq!(audits_of("P00").len(), 4, "the overview is audited again");
    }

    #[tokio::test]
    async fn test_an_answer_that_is_no_repair_is_asked_for_again() {
        let digest = a_digest_of_two_days();
        let (server, backend) = an_editor_auditor_and_reviser(
            move |_| digest.clone(),
            |user| {
                if user.contains("AUDIT LOCATION: P01") && user.contains("series and Bob reviewed")
                {
                    let line = line_id(user, "Alice posted");
                    format!("- P01 ||| {line} ||| Alice did not review it; Bob did.")
                } else {
                    "OK".to_string()
                }
            },
            |user| {
                // An ID that no daily item has, until the reviser is told so.
                let id = if user.contains("was rejected") {
                    "D0106.1"
                } else {
                    "D9999.1"
                };
                a_repair(
                    &[id],
                    "Alpha series reviewed",
                    "Alice posted v1 of the alpha series; Bob reviewed it.",
                )
            },
        )
        .await;

        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &two_days(),
            &backend,
        )
        .await
        .unwrap();

        assert!(
            output
                .ai
                .contains("Alice posted v1 of the alpha series; Bob reviewed it.")
        );
        let requests = server.received_requests().await.unwrap();
        let repairs: Vec<_> = requests
            .iter()
            .filter(|request| is_revise(request))
            .map(user_message)
            .collect();
        assert_eq!(repairs.len(), 4, "each mode is asked twice");
        assert!(repairs[1].contains("`D9999.1` is the ID of no daily item"));
    }

    #[tokio::test]
    async fn test_an_item_with_findings_is_no_digest() {
        let digest = a_digest_of_two_days();
        let (_server, backend) = an_editor_auditor_and_reviser(
            move |_| digest.clone(),
            |user| {
                if user.contains("AUDIT LOCATION: P01") {
                    let line = line_id(user, "Alice posted");
                    format!("- P01 ||| {line} ||| Alice did not review it; Bob did.")
                } else if user.contains("AUDIT LOCATION: P00") {
                    "- P00 ||| L0003 ||| Nobody reviewed it.".to_string()
                } else {
                    "OK".to_string()
                }
            },
            |user| {
                if user.contains("REPAIR ITEM P00") {
                    a_repair(&[], "", "Alice's alpha series was reviewed.")
                } else {
                    a_repair(
                        &["D0106.1", "D0107.1"],
                        "Alpha series reviewed",
                        "Alice posted v1 of the alpha series and Bob reviewed it.",
                    )
                }
            },
        )
        .await;

        let result = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &two_days(),
            &backend,
        )
        .await;

        let Err(err) = result else {
            panic!("a digest with findings was published");
        };
        let message = format!("{err:#}");
        assert!(message.contains("weekly digest (human) failed the factual audit"));
        assert!(
            message.contains(
                "P01: line 10 `Alice posted v1 of the alpha series and Bob reviewed it.` -- \
                 Alice did not review it; Bob did."
            ),
            "the findings are those of the last audit, of the repaired item: {message}"
        );
        assert!(
            message.contains("P00: line 3 `Alice's alpha series was reviewed.` -- Nobody"),
            "the overview is audited although an item has findings: {message}"
        );
    }

    #[tokio::test]
    async fn test_an_overview_with_findings_is_repaired_from_the_repaired_items() {
        let digest = a_digest_of_two_days().replace(
            "Alice's alpha series was reviewed.",
            "Everybody reviewed Alice's alpha series.",
        );
        let (server, backend) = an_editor_auditor_and_reviser(
            move |_| digest.clone(),
            |user| {
                if user.contains("AUDIT LOCATION: P01") && user.contains("series and Bob reviewed")
                {
                    let line = line_id(user, "Alice posted");
                    format!("- P01 ||| {line} ||| Alice did not review it; Bob did.")
                } else if user.contains("AUDIT LOCATION: P00") && user.contains("Everybody") {
                    "- P00 ||| L0003 ||| Only Bob reviewed it.".to_string()
                } else {
                    "OK".to_string()
                }
            },
            |user| {
                if user.contains("REPAIR ITEM P00") {
                    a_repair(&[], "", "Bob reviewed Alice's alpha series.")
                } else {
                    a_repair(
                        &["D0106.1", "D0107.1"],
                        "Alpha series reviewed",
                        "Alice posted v1 of the alpha series; Bob reviewed it.",
                    )
                }
            },
        )
        .await;

        let output = generate_periodic_digest(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            &two_days(),
            &backend,
        )
        .await
        .unwrap();

        assert!(
            output.ai.starts_with(
                "## The period in brief\n\nBob reviewed Alice's alpha series.\n\n\
                 ## Key developments\n"
            ),
            "{}",
            output.ai
        );
        let requests = server.received_requests().await.unwrap();
        let overviews: Vec<_> = requests
            .iter()
            .filter(|request| is_revise(request))
            .map(user_message)
            .filter(|request| request.contains("REPAIR ITEM P00"))
            .collect();
        assert_eq!(overviews.len(), 2, "one in each mode");
        let request = &overviews[0];
        assert!(request.contains("EVIDENCE:\n\nPERIOD FACTS:"));
        assert!(
            request.contains(
                "ITEM P01 (cites D0106.1 on 2025/01/06, D0107.1 on 2025/01/07)\n\
                 ### Alpha series reviewed\nAlice posted v1 of the alpha series; Bob reviewed it."
            ),
            "the overview is repaired from the items as they are repaired: {request}"
        );
        assert!(request.contains(
            "FINDINGS TO ADDRESS:\nP00: line 3 `Everybody reviewed Alice's alpha series.` -- \
             Only Bob reviewed it."
        ));
        assert!(request.contains("EXISTING ITEM:\n\nEverybody reviewed Alice's alpha series."));
        assert!(!request.contains("DAILY ITEMS OF THE PERIOD"));
    }

    /// A daily digest with a thread of the old `## Long threads` section, two
    /// notable threads, two bullets, and a line in a code block that looks
    /// like a heading.
    fn a_daily_digest_with_items() -> SubDigest {
        SubDigest {
            label: "2025/01/06".into(),
            content: "# Daily digest\n\n## Long threads\n\n### Old thread\n\nText.\n\n\
                      ## The day in brief\n\nOverview.\n\n## Notable threads\n\n\
                      ### First thread\n\nText.\n\n```text\n### not a heading\n```\n\n\
                      ## In brief\n\n- One bullet.\n- Another bullet.\n"
                .into(),
        }
    }

    #[test]
    fn test_the_editor_sees_the_id_of_every_daily_item() {
        let digest = a_daily_digest_with_items();
        let input = build_periodic_input(
            "2025/01/06 -- 2025/01/12",
            Granularity::Weekly,
            std::slice::from_ref(&digest),
        );
        for tagged in [
            "### [D0106.1] Old thread",
            "### [D0106.2] First thread",
            "- [D0106.3] One bullet.",
            "- [D0106.4] Another bullet.",
        ] {
            assert!(input.contains(tagged), "{tagged}");
        }
        assert!(
            input.contains("\n### not a heading\n"),
            "a line in a code block is no item"
        );
        let ids: Vec<_> = daily_items(std::slice::from_ref(&digest))
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(ids, ["D0106.1", "D0106.2", "D0106.3", "D0106.4"]);
    }

    fn known_ids() -> HashSet<&'static str> {
        HashSet::from(["D0106.1", "D0106.2", "D0106.3"])
    }

    /// A draft with all three sections and the three shapes of an item.
    const TAGGED_DRAFT: &str = "## The period in brief\n\nOverview.\n\n\
        ## Key developments\n\n### [D0106.1 D0106.2] First thread\n\nText.\n\n\
        ## In brief\n\n- [D0106.3] **Topic** -- one bullet.\n\n\
        [D0106.3] **Other** -- a paragraph.\n";

    #[test]
    fn test_a_draft_with_tagged_items_is_accepted() {
        assert!(structure_issues(TAGGED_DRAFT, &known_ids()).is_empty());
    }

    #[test]
    fn test_untagged_items_and_unknown_ids_are_rejected() {
        for (draft, expected) in [
            (
                TAGGED_DRAFT.replace("[D0106.1 D0106.2] ", ""),
                "`### First thread` does not begin with a tag",
            ),
            (
                TAGGED_DRAFT.replace("- [D0106.3] ", "- "),
                "`- **Topic** -- one bullet.` does not begin with a tag",
            ),
            (
                TAGGED_DRAFT.replace("[D0106.3] **Other**", "**Other**"),
                "`**Other** -- a paragraph.` does not begin with a tag",
            ),
            (
                TAGGED_DRAFT.replace("D0106.2", "D0106.9"),
                "`D0106.9`, cited by `First thread`, is the ID of no daily item",
            ),
            (
                TAGGED_DRAFT.replace("### [D0106.1 D0106.2] First thread", "### First [D0106.1]"),
                "`### First [D0106.1]` does not begin with a tag",
            ),
        ] {
            let issues = structure_issues(&draft, &known_ids());
            assert_eq!(issues.len(), 1, "{issues:?}");
            assert!(issues[0].contains(expected), "{issues:?}");
        }
    }

    #[test]
    fn test_the_sections_are_the_three_of_the_prompt_in_order() {
        let known = known_ids();
        let expected = [
            (
                TAGGED_DRAFT.replace("## Key developments", "## Highlights"),
                "`## Highlights` is not one of the sections",
            ),
            (
                format!("## In brief\n\n[D0106.3] **Topic** -- text.\n\n{TAGGED_DRAFT}"),
                "comes out of order or twice",
            ),
            (
                TAGGED_DRAFT.replace(
                    "## Key developments\n\n",
                    "## Key developments\n\nA sentence before any item.\n\n",
                ),
                "belongs to no item",
            ),
            (
                "## The period in brief\n\nOverview.\n".to_string(),
                "the digest has no item",
            ),
        ];
        for (draft, message) in expected {
            let issues = structure_issues(&draft, &known);
            assert!(
                issues.iter().any(|issue| issue.contains(message)),
                "{message}: {issues:?}"
            );
        }
    }

    #[test]
    fn test_a_long_thread_section_is_left_to_the_long_thread_check() {
        let draft = format!("## Long threads\n\n### Old\n\nText.\n\n{TAGGED_DRAFT}");
        assert!(structure_issues(&draft, &known_ids()).is_empty());
    }

    #[test]
    fn test_a_long_thread_line_below_an_in_brief_item_is_not_an_item() {
        let draft = TAGGED_DRAFT.replace(
            "one bullet.\n",
            &format!("one bullet.\n\n{LONG_THREAD_LINE}\n"),
        );
        assert!(structure_issues(&draft, &known_ids()).is_empty());
    }

    #[test]
    fn test_the_tags_are_removed_before_publication() {
        assert_eq!(
            strip_item_tags(TAGGED_DRAFT),
            "## The period in brief\n\nOverview.\n\n\
             ## Key developments\n\n### First thread\n\nText.\n\n\
             ## In brief\n\n- **Topic** -- one bullet.\n\n\
             **Other** -- a paragraph.\n"
        );
    }
}
