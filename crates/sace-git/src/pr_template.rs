//! Pull request templates and Markdown for Git export.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

const TEMPLATE_PATHS: [&str; 7] = [
    ".github/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    "docs/pull_request_template.md",
    "docs/PULL_REQUEST_TEMPLATE.md",
    "pull_request_template.md",
    "PULL_REQUEST_TEMPLATE.md",
    ".gitlab/merge_request_templates/Default.md",
];

const MAX_TEMPLATE_BYTES: u64 = 64 * 1024;
const STACK_START: &str = "<!-- sace-stack:start -->";
const STACK_END: &str = "<!-- sace-stack:end -->";

/// Finds the first readable UTF-8 template in the repository's GitHub or GitLab locations.
/// Resolved paths must stay inside the repository, and templates may be at most 64 KiB.
#[must_use]
pub fn discover_pr_template(repo_root: &Path) -> Option<String> {
    let root = sace_host::canonical_plain(repo_root).ok()?;
    TEMPLATE_PATHS
        .iter()
        .find_map(|relative| read_template(&root, relative))
}

pub(crate) fn discover_git_pr_template(index: &crate::plumbing::SliceIndex) -> Option<String> {
    TEMPLATE_PATHS
        .iter()
        .find_map(|path| index.read_template(path, MAX_TEMPLATE_BYTES))
}

fn read_template(root: &Path, relative: &str) -> Option<String> {
    let path = sace_host::canonical_plain(&root.join(relative)).ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_TEMPLATE_BYTES {
        return None;
    }

    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_TEMPLATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_TEMPLATE_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Formats a stack title from a zero-based slice index.
/// Single-slice exports retain the supplied title verbatim.
#[must_use]
pub fn render_slice_title(
    base_title: &str,
    slice_index: usize,
    total_slices: usize,
    slice_summary: Option<&str>,
) -> String {
    if total_slices <= 1 {
        return base_title.to_owned();
    }

    let number = slice_index.saturating_add(1);
    let mut title = format!("[{number}/{total_slices}] {base_title}");
    if let Some(summary) = slice_summary.map(str::trim).filter(|text| !text.is_empty()) {
        title.push_str(": ");
        title.push_str(summary);
    }
    title
}

/// One slice of the stack, with forge metadata once its PR has been opened.
#[derive(Debug, Clone, Copy)]
pub struct StackEntry<'a> {
    pub branch: &'a str,
    pub title: &'a str,
    pub pr_url: Option<&'a str>,
    pub pr_number: Option<u64>,
}

/// Navigation for one PR. Entries are ordered from the base of the stack to its tip.
#[derive(Debug, Clone, Copy)]
pub struct StackNav<'a> {
    /// Zero-based index of the current PR in the entries.
    pub slice_index: usize,
    pub entries: &'a [StackEntry<'a>],
}

/// Content available when a slice's PR body is first created.
#[derive(Debug, Default)]
pub struct PrBodyOptions<'a> {
    pub custom_body: Option<&'a str>,
    pub template: Option<&'a str>,
    pub files_written: &'a [String],
    /// A preformatted Markdown section.
    pub affected_tests_md: Option<&'a str>,
    pub stack: Option<&'a StackNav<'a>>,
}

/// Renders custom Markdown, the repository template, and the generated export details.
#[must_use]
pub fn render_pr_body(opts: &PrBodyOptions<'_>) -> String {
    let mut body = String::new();
    for section in [opts.custom_body, opts.template].into_iter().flatten() {
        push_section(&mut body, section);
    }

    let count = opts.files_written.len();
    let noun = if count == 1 { "file" } else { "files" };
    let mut summary = format!("## SACE export\n\nWrote {count} {noun}.");
    if count > 0 {
        summary.push_str("\n\n");
        for path in opts.files_written {
            let _ = writeln!(summary, "- {}", markdown_text(path));
        }
    }
    push_section(&mut body, &summary);

    if let Some(affected_tests) = opts.affected_tests_md {
        push_section(&mut body, affected_tests);
    }
    if let Some(stack) = opts.stack {
        return upsert_stack_nav(&body, &render_stack_nav(stack));
    }
    body
}

fn push_section(body: &mut String, section: &str) {
    if section.trim().is_empty() {
        return;
    }
    if !body.is_empty() {
        body.push_str("\n\n");
    }
    body.push_str(section.trim_matches(['\r', '\n']));
}

/// Renders the stack table without its enclosing markers, ready for [`upsert_stack_nav`].
#[must_use]
pub fn render_stack_nav(stack: &StackNav<'_>) -> String {
    let mut table =
        String::from("## PR stack\n\n| Slice | Branch | Title | PR |\n| --- | --- | --- | --- |\n");
    for (index, entry) in stack.entries.iter().enumerate() {
        let slice = index + 1;
        let current = if index == stack.slice_index {
            " **this PR**"
        } else {
            ""
        };
        let branch = markdown_text(entry.branch);
        let title = markdown_text(entry.title);
        let pr = stack_pr_reference(entry);
        let _ = writeln!(table, "| {slice}{current} | {branch} | {title} | {pr} |");
    }
    table
}

fn stack_pr_reference(entry: &StackEntry<'_>) -> String {
    let number = entry.pr_number.map(|number| format!("#{number}"));
    if let Some(url) = entry.pr_url.filter(|url| {
        (url.starts_with("https://") || url.starts_with("http://"))
            && !url.chars().any(|c| c.is_whitespace() || c.is_control())
            && !url.contains(['<', '>', '\\'])
    }) {
        let label = number.as_deref().unwrap_or("View PR");
        return format!("[{label}](<{url}>)");
    }
    number.unwrap_or_else(|| "Pending".to_owned())
}

fn markdown_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\r' | '\n' => escaped.push(' '),
            '\\' | '|' | '@' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '~' | '$' => {
                escaped.push('\\');
                escaped.push(character);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Replaces a single marked stack table, or appends one when neither marker is present.
/// Surrounding bytes are preserved. Ambiguous or incomplete marker pairs are left alone.
#[must_use]
pub fn upsert_stack_nav(existing_body: &str, nav_md: &str) -> String {
    let mut start = None;
    let mut end = None;
    let mut offset = 0;
    for line in existing_body.split_inclusive('\n') {
        let marker = line.trim_end_matches(['\r', '\n']);
        match marker {
            STACK_START if start.is_none() && end.is_none() => start = Some(offset),
            STACK_END if start.is_some() && end.is_none() => end = Some(offset + marker.len()),
            STACK_START | STACK_END => return existing_body.to_owned(),
            _ => {}
        }
        offset += line.len();
    }

    let nav = nav_md.trim_matches(['\r', '\n']);
    let block = format!("{STACK_START}\n{nav}\n{STACK_END}");
    match (start, end) {
        (Some(start), Some(end)) => {
            format!(
                "{}{block}{}",
                &existing_body[..start],
                &existing_body[end..]
            )
        }
        (None, None) if existing_body.is_empty() => block,
        (None, None) => format!("{existing_body}\n\n{block}"),
        _ => existing_body.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PrBodyOptions, STACK_END, STACK_START, StackEntry, StackNav, discover_pr_template,
        render_pr_body, render_slice_title, render_stack_nav, upsert_stack_nav,
    };
    use std::fs;

    #[test]
    fn discovery_uses_all_paths_in_priority_order() -> std::io::Result<()> {
        let root = crate::scratch_dir("pr-template-order");
        fs::create_dir_all(&root)?;
        assert_eq!(discover_pr_template(&root), None);

        // Case-insensitive filesystems alias the two GitHub spellings. The last write
        // then supplies both, and removing either spelling removes the shared file.
        let paths = [
            ".github/pull_request_template.md",
            ".github/PULL_REQUEST_TEMPLATE.md",
            "docs/pull_request_template.md",
            "docs/PULL_REQUEST_TEMPLATE.md",
            "pull_request_template.md",
            "PULL_REQUEST_TEMPLATE.md",
            ".gitlab/merge_request_templates/Default.md",
        ];
        for relative in paths.into_iter().rev() {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, relative)?;
        }
        for relative in paths {
            let path = root.join(relative);
            if path.exists() {
                assert_eq!(discover_pr_template(&root).as_deref(), Some(relative));
                fs::remove_file(path)?;
            }
        }
        assert_eq!(discover_pr_template(&root), None);
        fs::remove_dir_all(root)
    }

    #[test]
    fn discovery_rejects_oversized_and_non_utf8_templates() -> std::io::Result<()> {
        let root = crate::scratch_dir("pr-template-size");
        fs::create_dir_all(root.join(".github"))?;
        let primary = root.join(".github/pull_request_template.md");
        fs::write(root.join("pull_request_template.md"), "fallback")?;

        let at_limit = "a".repeat(64 * 1024);
        fs::write(&primary, &at_limit)?;
        assert_eq!(discover_pr_template(&root), Some(at_limit));

        fs::write(&primary, vec![b'a'; 64 * 1024 + 1])?;
        assert_eq!(discover_pr_template(&root).as_deref(), Some("fallback"));
        fs::write(&primary, [0xff])?;
        assert_eq!(discover_pr_template(&root).as_deref(), Some("fallback"));
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn discovery_rejects_symlinks_escaping_the_root() -> std::io::Result<()> {
        let sandbox = crate::scratch_dir("pr-template-symlink");
        let root = sandbox.join("repo");
        let outside = sandbox.join("repo-other");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&outside)?;
        fs::write(outside.join("pull_request_template.md"), "private")?;
        fs::write(root.join("pull_request_template.md"), "fallback")?;

        sace_host::link_any(&outside, &root.join(".github"))?;
        assert_eq!(discover_pr_template(&root).as_deref(), Some("fallback"));

        fs::remove_file(root.join(".github"))?;
        fs::create_dir(root.join(".github"))?;
        sace_host::link_any(
            &outside.join("pull_request_template.md"),
            &root.join(".github/pull_request_template.md"),
        )?;
        assert_eq!(discover_pr_template(&root).as_deref(), Some("fallback"));
        fs::remove_dir_all(sandbox)
    }

    #[test]
    fn titles_keep_the_single_slice_title_and_number_every_stacked_slice() {
        assert_eq!(render_slice_title("Update", 0, 0, Some("API")), "Update");
        assert_eq!(render_slice_title("Update", 0, 1, Some("API")), "Update");
        assert_eq!(
            [
                render_slice_title("Update", 0, 3, Some("API")),
                render_slice_title("Update", 1, 3, Some("API")),
                render_slice_title("Update", 2, 3, Some(" ")),
            ],
            ["[1/3] Update: API", "[2/3] Update: API", "[3/3] Update"]
        );
        assert_eq!(render_slice_title("Update", 0, 2, None), "[1/2] Update");
    }

    #[test]
    fn body_composes_sections_and_links_open_prs_in_stack_order() {
        let entries = [
            StackEntry {
                branch: "feature/api",
                title: "API | changes",
                pr_url: Some("https://example.test/project/pull/41"),
                pr_number: Some(41),
            },
            StackEntry {
                branch: "feature/ui",
                title: "UI\nchanges",
                pr_url: None,
                pr_number: None,
            },
        ];
        let stack = StackNav {
            slice_index: 1,
            entries: &entries,
        };
        let body = render_pr_body(&PrBodyOptions {
            custom_body: Some("## Why\n\nCustom explanation"),
            template: Some("## Checklist\n\n- [ ] Reviewed"),
            files_written: &["src/api.rs".into()],
            affected_tests_md: Some("## Affected tests\n\n- cargo test"),
            stack: Some(&stack),
        });

        assert!(body.starts_with(concat!(
            "## Why\n\nCustom explanation\n\n",
            "## Checklist\n\n- [ ] Reviewed\n\n",
            "## SACE export\n\nWrote 1 file.\n\n- src/api.rs\n\n",
            "## Affected tests\n\n- cargo test\n\n",
            "<!-- sace-stack:start -->\n## PR stack\n\n",
        )));
        assert!(body.contains(concat!(
            "| 1 | feature/api | API \\| changes | ",
            "[#41](<https://example.test/project/pull/41>) |",
        )));
        assert!(body.contains("| 2 **this PR** | feature/ui | UI changes | Pending |"));
        assert!(body.ends_with(STACK_END));
        assert_eq!(upsert_stack_nav(&body, &render_stack_nav(&stack)), body);
    }

    #[test]
    fn body_has_a_summary_when_optional_content_is_missing() {
        assert_eq!(
            render_pr_body(&PrBodyOptions::default()),
            "## SACE export\n\nWrote 0 files."
        );
    }

    #[test]
    fn upsert_preserves_prose_around_the_stack_and_is_idempotent() {
        let before = format!("Intro mentions {STACK_START} inline.\r\n\r\n");
        let after = "\r\n\r\nHuman notes  \r\n";
        let original = format!("{before}{STACK_START}\r\nOld links\r\n{STACK_END}{after}");
        let updated = upsert_stack_nav(&original, "New links");
        assert_eq!(
            updated,
            format!("{before}{STACK_START}\nNew links\n{STACK_END}{after}")
        );
        assert_eq!(upsert_stack_nav(&updated, "New links"), updated);

        let body = "Human intro  \n";
        let appended = upsert_stack_nav(body, "First links");
        assert!(appended.starts_with(body));
        assert_eq!(upsert_stack_nav(&appended, "First links"), appended);
    }

    #[test]
    fn upsert_preserves_bodies_with_incomplete_or_ambiguous_markers() {
        for body in [
            format!("{STACK_START}\nHuman notes"),
            format!("{STACK_END}\n{STACK_START}"),
            format!("{STACK_START}\n{STACK_START}\n{STACK_END}"),
            format!("{STACK_START}\n{STACK_END}\n{STACK_START}\n{STACK_END}"),
        ] {
            assert_eq!(upsert_stack_nav(&body, "New links"), body);
        }
    }
}
