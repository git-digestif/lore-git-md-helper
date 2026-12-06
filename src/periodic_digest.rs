//! Periodic (weekly/monthly) digest generation from daily digests.

use std::collections::HashSet;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use regex::Regex;

use crate::ai_backend::{Backend, is_mock};
use crate::audit::MAX_ISSUES;
use crate::summarize::normalize_headings;

const PERIODIC_DIGEST_AGENT: &str = include_str!("../prompts/git-periodic-digest.md");

const PROJECT_CONTEXT: &str = include_str!("../prompts/git-project-context.md");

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

/// Where the items of a daily digest start: the index of the line and the
/// length of its marker, for every `###` heading and every bullet of
/// `## In brief`.
fn daily_item_starts(md: &str) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut in_brief = false;
    let mut fenced = false;
    for (index, line) in md.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            in_brief = heading_key(heading) == "in brief";
        } else if line.starts_with("### ") {
            starts.push((index, 4));
        } else if in_brief && line.starts_with("- ") {
            starts.push((index, 2));
        }
    }
    starts
}

/// A daily digest as the editor sees it: every item begins with its ID, such
/// as `### [D1117.3] Title`.
fn tagged_daily_digest(label: &str, md: &str) -> String {
    let mut starts = daily_item_starts(md).into_iter().enumerate().peekable();
    let mut out = String::with_capacity(md.len());
    for (index, line) in md.split_inclusive('\n').enumerate() {
        match starts.next_if(|(_, (first, _))| *first == index) {
            Some((number, (_, marker))) => {
                let (lead, rest) = line.split_at(marker);
                out.push_str(&format!("{lead}[{}] {rest}", item_id(label, number + 1)));
            }
            None => out.push_str(line),
        }
    }
    out
}

/// The IDs of all the items of the daily digests.
fn daily_item_ids(digests: &[SubDigest]) -> HashSet<String> {
    digests
        .iter()
        .flat_map(|digest| {
            let count = daily_item_starts(&digest.content).len();
            (1..=count).map(|number| item_id(&digest.label, number))
        })
        .collect()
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
    /// What its first line begins with: `### `, `- ` or nothing.
    marker: &'a str,
    /// The rest of its first line.
    text: &'a str,
}

/// The items of a periodic digest, and what is wrong with the way its
/// sections are laid out.
fn scan_draft(draft: &str) -> (Vec<DraftItem<'_>>, Vec<String>) {
    let mut items = Vec::new();
    let mut issues = Vec::new();
    let mut section = None;
    let mut after_blank = true;
    let mut stray_text = false;
    for (index, line) in draft.lines().enumerate() {
        let text = line.trim();
        if let Some(heading) = line.strip_prefix("## ") {
            let key = heading_key(heading);
            match SECTIONS.iter().position(|name| *name == key) {
                Some(position) if section.is_none_or(|current| position > current) => {
                    section = Some(position);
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
    (items, issues)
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
fn tag_issues(items: &[DraftItem<'_>], known: &HashSet<String>) -> Vec<String> {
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
fn structure_issues(draft: &str, known: &HashSet<String>) -> Vec<String> {
    let (items, mut issues) = scan_draft(draft);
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
    let (items, _) = scan_draft(draft);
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

/// The digest without the long-thread lines that no sub-period digest
/// has, so that an invented figure is never published.
fn without_invented_long_thread_lines(digest: &str, digests: &[SubDigest]) -> String {
    static BLANKS: OnceLock<Regex> = OnceLock::new();
    let known = known_long_thread_keys(digests);
    let kept = long_thread_line().replace_all(digest, |found: &regex::Captures| {
        let text = found[0].to_string();
        if known.contains(long_thread_key(&text)) {
            text
        } else {
            String::new()
        }
    });
    let blanks = BLANKS.get_or_init(|| Regex::new(r"\n{3,}").unwrap());
    blanks.replace_all(&kept, "\n\n").into_owned()
}

/// One mode's digest.  A draft whose items are not tagged properly, or that
/// does not treat long threads as described above, is written again once.
/// If the second draft is not tagged properly either, there is no digest; if
/// it only has long-thread lines that were not copied, it is published
/// without them.
async fn generate_mode(
    mode: &str,
    system: &str,
    user_msg: &str,
    digests: &[SubDigest],
    backend: &Backend,
    granularity: Granularity,
    clean: fn(&str) -> String,
) -> Result<String> {
    let label = granularity.label();
    let known = daily_item_ids(digests);
    let issues_of = |draft: &str| {
        let mut issues = structure_issues(draft, &known);
        issues.extend(long_thread_issues(draft, digests));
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
    let draft = chat(prompt.clone()).await?;
    if is_mock(backend) {
        return Ok(draft);
    }
    let issues = issues_of(&draft);
    if issues.is_empty() {
        return Ok(strip_item_tags(&draft));
    }
    eprintln!(
        "[periodic] {label} digest ({mode}) rejected: {}",
        issues.join("; ")
    );
    let findings: String = issues.iter().map(|issue| format!("- {issue}\n")).collect();
    let draft = chat(format!(
        "{prompt}\n\nYour previous draft was rejected:\n{findings}\
         Write the whole digest again and fix every point."
    ))
    .await?;
    let issues = issues_of(&draft);
    if issues.is_empty() {
        return Ok(strip_item_tags(&draft));
    }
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
    Ok(strip_item_tags(&without_invented_long_thread_lines(
        &draft, digests,
    )))
}

/// Generate a periodic digest from sub-period digests.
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

    let human = generate_mode(
        "human",
        &system,
        &user_msg,
        digests,
        backend,
        granularity,
        normalize_headings,
    )
    .await?;
    let ai = generate_mode(
        "ai",
        &system,
        &user_msg,
        digests,
        backend,
        granularity,
        str::to_string,
    )
    .await?;

    Ok(PeriodicDigestOutput { human, ai })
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

    /// An editor that answers every request with `reply(user message)`, and
    /// the backend that talks to it.
    async fn an_editor(
        reply: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> (wiremock::MockServer, Backend) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(move |request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let user = body["messages"][1]["content"].as_str().unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": reply(user)}}]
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
        assert_eq!(requests.len(), 4, "each mode is asked twice");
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
        assert_eq!(requests.len(), 4, "each mode is asked twice");
        assert!(requests.iter().any(|request| {
            String::from_utf8_lossy(&request.body).contains("does not begin with a tag")
        }));
    }

    #[tokio::test]
    async fn test_a_digest_that_stays_untagged_is_an_error() {
        let untagged = a_period_with_the_line_on_its_item().replace("[D0106.1] ", "");
        let (_server, backend) = an_editor(move |_| untagged.clone()).await;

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
        let ids = daily_item_ids(std::slice::from_ref(&digest));
        let expected = ["D0106.1", "D0106.2", "D0106.3", "D0106.4"].map(String::from);
        assert_eq!(ids, HashSet::from(expected));
    }

    fn known_ids() -> HashSet<String> {
        HashSet::from(["D0106.1", "D0106.2", "D0106.3"].map(String::from))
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
