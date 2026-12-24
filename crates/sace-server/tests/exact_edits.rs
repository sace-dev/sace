//! Whole-file writes and small edits of Python and TypeScript files, whose methods are cut out of
//! the text of their class: what `sgp` shows and commits is the same edit made on plain text.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_adapter_md::MarkdownAdapter;
use sace_adapter_py::PyAdapter;
use sace_adapter_rs::RustAdapter;
use sace_adapter_text::TextAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::{CommitEngine, InMemoryParseError, LanguageAdapter, ObjectStore};
use sace_model::{Commit, ContainerId, ProjectedContainer, Snapshot, SymbolMapEntry};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::source_inventory::{SourceInput, SourceKind, SourceStatus};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

const SEED: (&str, &str) = ("seed.py", "SEED = 1\n");

/// A repository of one file, on the store that keeps exact bytes.
struct Repo<'a> {
    server: SgpServer,
    store: SqliteStore,
    adapter: &'a dyn LanguageAdapter,
}

impl<'a> Repo<'a> {
    fn new(adapter: &'a dyn LanguageAdapter, path: &str, text: &str) -> Self {
        Self::stored_as(adapter, path, text, text)
    }

    /// The file `text`, whose symbols were read from `stored`, as an older adapter wrote it.
    fn stored_as(adapter: &'a dyn LanguageAdapter, path: &str, text: &str, stored: &str) -> Self {
        let mut store = SqliteStore::open_in_memory(64).unwrap();
        let snap = adapter.parse_in_memory(path, stored).unwrap();
        let root = Commit::new(vec![], snap.snapshot_id.clone(), "seed", 0, BTreeSet::new());
        let input = SourceInput {
            path: path.as_bytes().to_vec(),
            kind: SourceKind::File { executable: false },
            size: Some(text.len() as u64),
            status: SourceStatus::Indexed,
            reason: None,
            content: Some(Box::new(Cursor::new(text.as_bytes().to_vec()))),
        };
        store
            .bulk_initial_import_with_sources(snap, root, "main", [Ok(input)])
            .unwrap();
        Self {
            server: SgpServer::new(1, 32),
            store,
            adapter,
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> Result<Value, String> {
        let request = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        let reply = self.server.handle(&mut self.store, self.adapter, &request);
        if reply.ok {
            Ok(reply.result)
        } else {
            Err(reply.result.to_string())
        }
    }

    fn begin(&mut self) -> u64 {
        let tx = self.call("begin_tx", json!({})).unwrap();
        tx["tx_id"].as_u64().unwrap()
    }

    fn write(&mut self, tx: u64, path: &str, text: &str) -> Result<Value, String> {
        self.call(
            "write_file",
            json!({ "tx_id": tx, "path": path, "content": text, "overwrite": true }),
        )
    }

    fn commit(&mut self, tx: u64) -> Result<Value, String> {
        self.call("commit", json!({ "tx_id": tx, "message": "change" }))
    }

    /// `path` as the open transaction shows it.
    fn view(&self, tx: u64, path: &str) -> Option<String> {
        let tx = self.server.commit_engine().active_tx(tx).unwrap();
        let staged = tx.container_writes.values().find(|c| c.path_meta == path);
        let container = match staged {
            Some(container) => container.container_id.clone(),
            None => self
                .store
                .find_container_by_path_in_snapshot(&tx.base_snapshot_id, path)
                .unwrap()?,
        };
        let seeds = BTreeSet::from([container.clone()]);
        let overlay = CommitEngine::tx_overlay_containers(&self.store, tx, &seeds).unwrap();
        let shown = self
            .adapter
            .project_container(&overlay, &container)
            .unwrap();
        shown.files.get(path).cloned()
    }

    /// The committed bytes of `path`.
    fn bytes(&self, path: &str) -> Option<String> {
        let head = self.store.get_ref("main").unwrap();
        let bytes = self.store.read_source(&head, path.as_bytes(), 1 << 20);
        bytes.ok().map(|bytes| String::from_utf8(bytes).unwrap())
    }
}

/// Classes that hold nothing but methods: their own text is no valid class without them.
const METHODS_ONLY: &str = "\
class A:
    def m(self):
        return 1

    def n(self):
        return 2


class B:

    @property
    def p(self):
        return 3
";

/// Failing before the fix: the class was analysed before its methods were staged, and refused
/// with "Expected an indented block after `class` definition".
#[test]
fn a_new_file_can_have_classes_of_only_methods() {
    let adapter = PyAdapter::new();
    let mut repo = Repo::new(&adapter, SEED.0, SEED.1);
    let tx = repo.begin();
    repo.write(tx, "a.py", METHODS_ONLY).unwrap();
    repo.commit(tx).unwrap();
    assert_eq!(repo.bytes("a.py").as_deref(), Some(METHODS_ONLY));
}

/// The same for a file that has the class with other text around or instead of its methods.
#[test]
fn an_overwritten_file_can_get_and_lose_classes_of_only_methods() {
    let adapter = PyAdapter::new();
    let fields = "class A:\n    x = 1\n\n    def m(self):\n        return self.x\n";
    let mut repo = Repo::new(&adapter, "a.py", "class A:\n    x = 1\n");
    for text in [METHODS_ONLY, fields, METHODS_ONLY, "class B:\n    y = 2\n"] {
        let tx = repo.begin();
        repo.write(tx, "a.py", text).unwrap();
        repo.commit(tx).unwrap();
        assert_eq!(repo.bytes("a.py").as_deref(), Some(text));
    }
}

/// One batch still refuses what one symbol at a time refused, and leaves the transaction empty.
#[test]
fn a_file_that_does_not_parse_stages_nothing() {
    let adapter = PyAdapter::new();
    let mut repo = Repo::new(&adapter, SEED.0, SEED.1);
    let tx = repo.begin();
    let broken = format!("{METHODS_ONLY}\nclass C:\nx = 1\n");
    repo.write(tx, "a.py", &broken).unwrap_err();
    assert_eq!(repo.view(tx, "a.py"), None);
    let staged = repo.server.commit_engine().active_tx(tx).unwrap();
    assert!(staged.writes.is_empty() && staged.container_writes.is_empty());
}

/// The `sgp` step that replaces `old` by `new` in the file `path`.
fn edit(path: &str, old: &str, new: &str) -> Value {
    json!({ "op": "edit", "path": path, "old": old, "new": new })
}

impl Repo<'_> {
    fn step(&mut self, tx: u64, step: &Value) -> Result<Value, String> {
        let tx = json!({ "tx_id": tx, "auto_abort_on_error": false });
        self.call("sgp", json!({ "tx": tx, "steps": [step] }))
    }
}

/// Text that the file view does not show as it is: blank lines and spaces at line ends.
const LOOSE: &str =
    "import os\n\n\n\n\nA = 1   \n\n\n\ndef f(x):\n    return x\n\n\n\n\nB = 2\n\n\n";

/// Failing before the fix: the commit of a file created and then edited in one transaction was
/// refused with "the staged whole-file projection changed".
#[test]
fn a_file_can_be_created_and_edited_in_one_transaction() {
    let adapter = PyAdapter::new();
    let crlf = LOOSE.replace('\n', "\r\n");
    for text in [METHODS_ONLY, LOOSE, &crlf] {
        let mut repo = Repo::new(&adapter, SEED.0, SEED.1);
        let tx = repo.begin();
        repo.write(tx, "a.py", text).unwrap();
        let mut wanted = text.to_owned();
        for (old, new) in [("return ", "return 1 + "), ("1 + ", "10 + ")] {
            let line = |from: &str| {
                let line = from.lines().rfind(|line| line.contains("return")).unwrap();
                line.trim().to_owned()
            };
            let (old, new) = (line(&wanted), line(&wanted).replace(old, new));
            repo.step(tx, &edit("a.py", &old, &new)).unwrap();
            wanted = wanted.replace(&old, &new);
        }
        repo.commit(tx).unwrap();
        assert_eq!(repo.bytes("a.py"), Some(wanted));
    }
}

/// The same for a file that the transaction overwrites.
#[test]
fn a_file_can_be_overwritten_and_edited_in_one_transaction() {
    let adapter = PyAdapter::new();
    let mut repo = Repo::new(&adapter, "a.py", LOOSE);
    let tx = repo.begin();
    let text = LOOSE.replace("B = 2", "B = 3  \n\n\n\nC = 4");
    repo.write(tx, "a.py", &text).unwrap();
    repo.step(tx, &edit("a.py", "return x", "return -x"))
        .unwrap();
    repo.commit(tx).unwrap();
    assert_eq!(
        repo.bytes("a.py"),
        Some(text.replace("return x", "return -x"))
    );
}

/// Failing before the fix: "the staged whole-file path was moved or deleted".
#[test]
fn a_file_can_be_created_and_deleted_in_one_transaction() {
    let adapter = PyAdapter::new();
    let mut repo = Repo::new(&adapter, SEED.0, SEED.1);
    let tx = repo.begin();
    repo.write(tx, "a.py", LOOSE).unwrap();
    repo.write(tx, "b.py", METHODS_ONLY).unwrap();
    let delete =
        json!({ "op": "delete", "path": "a.py", "scope": "file", "cascade_symbols": true });
    repo.step(tx, &delete).unwrap();
    repo.commit(tx).unwrap();
    assert_eq!(repo.bytes("a.py"), None);
    assert_eq!(repo.bytes("b.py").as_deref(), Some(METHODS_ONLY));
}

/// Failing before the fix, like the deletion.
#[test]
fn a_file_can_be_created_and_moved_in_one_transaction() {
    let ts = TsAdapter::default();
    let md = MarkdownAdapter::new();
    let spaced = "export function f() { return 1; }\r\n  \r\nexport const z = 2;\r\n";
    let cases: [(&dyn LanguageAdapter, _, _); 3] = [
        (&ts, "ts", spaced),
        (&md, "md", "# F\n\n\n\n## G\n\n\n"),
        (&md, "md", "# F\r\n   \n## G\n"),
    ];
    for (adapter, kind, text) in cases {
        let mut repo = Repo::new(adapter, &format!("seed.{kind}"), "");
        let (from, to) = (format!("a.{kind}"), format!("b.{kind}"));
        let tx = repo.begin();
        repo.write(tx, &from, text).unwrap();
        let moves = json!([{ "from_path": from, "to_path": to }]);
        repo.step(tx, &json!({ "op": "move", "moves": moves }))
            .unwrap();
        repo.commit(tx).unwrap();
        assert_eq!(repo.bytes(&from), None);
        assert_eq!(repo.bytes(&to).as_deref(), Some(text));
    }
}

/// A move takes only the symbols of a file. If they do not have all its bytes, the staged file
/// stays behind, so that the commit is refused and does not lose them.
#[test]
fn a_move_does_not_drop_bytes_that_the_symbols_do_not_have() {
    let adapter = PyAdapter::new();
    let snap = adapter.parse_in_memory("a.py", "").unwrap();
    let id = snap.containers.keys().next().unwrap().clone();
    for (text, lossless) in [("", true), ("\n\n\n", false)] {
        let mut repo = Repo::new(&adapter, SEED.0, SEED.1);
        let mut engine = CommitEngine::new(1);
        let tx = engine.begin_tx(&mut repo.store, "s", "main").unwrap();
        engine
            .stage_create_container(&repo.store, tx, snap.containers[&id].clone())
            .unwrap();
        engine
            .stage_source_write(&repo.store, &adapter, tx, "a.py", &id, text.into())
            .unwrap();
        let (none, gone) = (BTreeSet::new(), vec![id.clone()]);
        engine
            .stage_move_batch(&repo.store, &adapter, tx, vec![], vec![], gone, &none)
            .unwrap();
        let staged = &engine.active_tx(tx).unwrap().staged_source_writes;
        assert_eq!(staged.is_empty(), lossless, "{text:?} {staged:?}");
        if !lossless {
            let refused = engine.commit(&mut repo.store, &adapter, tx).unwrap_err();
            assert!(
                refused.to_string().contains("moved or deleted"),
                "{refused}"
            );
        }
    }
}

/// Failing before the fix: the new line counts as text of the class, and the methods, whose places
/// are counted in lines of that text, moved below it or into it.
#[test]
fn text_added_around_the_methods_of_a_class_stays_there() {
    const PY: &str = "\
class B:
    \"\"\"Doc.\"\"\"

    # first
    def m(self):
        return 1

    # between
    def n(self):
        return 2
    # end


C = 1
";
    const TS: &str = "\
class B {
  // first
  m() {
    return 1;
  }

  // between
  n() {
    return 2;
  }
  // end
}
";
    let (py, ts) = (PyAdapter::new(), TsAdapter::default());
    let cases: [(&dyn LanguageAdapter, &str, &str, &str); 2] =
        [(&py, "a.py", PY, "# "), (&ts, "a.ts", TS, "// ")];
    for (adapter, path, text, mark) in cases {
        for crlf in [false, true] {
            let text = if crlf {
                text.replace('\n', "\r\n")
            } else {
                text.to_owned()
            };
            let eol = if crlf { "\r\n" } else { "\n" };
            for line in ["first", "between", "end"] {
                let pad = if path == "a.py" { "    " } else { "  " };
                let old = format!("{pad}{mark}{line}{eol}");
                let note = format!("{pad}{mark}note{eol}");
                let two = format!("{note}{eol}{note}");
                for new in [
                    format!("{note}{old}"),
                    format!("{old}{note}"),
                    format!("{two}{old}{two}"),
                    String::new(),
                ] {
                    let mut repo = Repo::new(adapter, path, &text);
                    let tx = repo.begin();
                    let wanted = text.replace(&old, &new);
                    repo.step(tx, &edit(path, &old, &new)).unwrap();
                    assert_eq!(
                        repo.view(tx, path).as_ref(),
                        Some(&wanted),
                        "{old:?} {new:?}"
                    );
                    repo.commit(tx).unwrap();
                    assert_eq!(repo.bytes(path), Some(wanted));
                }
            }
        }
    }
}

/// The same when the class is written with its whole own text, which does not show the methods.
#[test]
fn a_class_body_written_again_keeps_its_methods_in_place() {
    let adapter = PyAdapter::new();
    let text = "class A:\n    x = 1\n\n    def m(self):\n        return 1\n    # end\n";
    let body = "class A:\n    x = 1\n\n\n    # end\n";
    for (new, wanted) in [
        (
            body.replace("# end\n", "# end\n    # note\n"),
            Some(text.replace("# end\n", "# end\n    # note\n")),
        ),
        (
            body.replace("x = 1\n", "x = 1\n    y = 2\n"),
            Some(text.replace("x = 1\n", "x = 1\n    y = 2\n")),
        ),
        // Without the blank line that a method leaves behind.
        (body.replace("\n\n\n", "\n\n"), Some(text.to_owned())),
    ] {
        let mut repo = Repo::new(&adapter, "a.py", text);
        let tx = repo.begin();
        let step = json!({ "op": "edit", "target": "a.py::A", "body": new });
        repo.step(tx, &step).unwrap();
        assert_eq!(repo.view(tx, "a.py"), wanted, "{new}");
    }
}

/// Failing before the fix: blank lines added above the first symbol were shown but not committed.
#[test]
fn blank_lines_added_at_the_start_of_a_file_are_committed() {
    let (py, ts) = (PyAdapter::new(), TsAdapter::default());
    let cases: [(&dyn LanguageAdapter, _, _, _); 3] = [
        (&py, "a.py", "class A:\n    x = 1\n", "class A:\n"),
        (&py, "a.py", "class A:\r\n    x = 1\r\n", "class A:\r\n"),
        (&ts, "a.ts", "class A {\n  x = 1;\n}\n", "class A {\n"),
    ];
    for (adapter, path, text, first) in cases {
        let mut repo = Repo::new(adapter, path, text);
        let tx = repo.begin();
        let step = edit(path, first, &format!("\n\n{first}"));
        repo.step(tx, &step).unwrap();
        let view = repo.view(tx, path).unwrap();
        assert_eq!(
            view.replace("\r\n", "\n"),
            format!("\n\n{text}").replace("\r\n", "\n")
        );
        repo.commit(tx).unwrap();
        assert_eq!(repo.bytes(path), Some(view));
    }
}

/// A repeatable stream of numbers below a bound.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % bound.max(1) as u64).unwrap()
    }
}

/// Random edits of one to three lines, each compared with the same edit of plain text: an edit
/// that is accepted reads, and is committed, exactly like it, and a refused one changes nothing.
#[test]
fn random_line_edits_equal_the_edit_of_plain_text() {
    const PY: &str = "class A:\n    x = 1\n\n    # one\n\n    def m(self):\n        return 1\n    # two\n    def n(self):\n        return 2\n\n    y = 3\n\n    @staticmethod\n    def o():\n        return 4\n    # end\n\n\nclass B:\n    def p(self):\n        return 5\n\n\nZ = 6\n";
    const TS: &str = "class A {\n  x = 1;\n\n  // one\n\n  m() {\n    return 1;\n  }\n  // two\n  n() {\n    return 2;\n  }\n\n  y = 3;\n\n  o() { return 4; } // tail\n  // end\n}\n\nclass B {\n  p() {\n    return 5;\n  }\n}\n\nconst z = 6;\n";
    let (py, ts) = (PyAdapter::new(), TsAdapter::default());
    let cases: [(&dyn LanguageAdapter, _, _, _); 2] =
        [(&py, "a.py", PY, "    #"), (&ts, "a.ts", TS, "  //")];
    for (adapter, path, start, comment) in cases {
        let mut random = Random(0x5ace);
        let mut accepted = 0;
        for _ in 0..40 {
            let mut repo = Repo::new(adapter, path, start);
            let tx = repo.begin();
            let mut text = start.to_owned();
            for edit_no in 0..5 {
                let lines: Vec<&str> = text.split_inclusive('\n').collect();
                let from = random.below(lines.len());
                let to = (from + 1 + random.below(3)).min(lines.len());
                let at = from + random.below(to - from + 1);
                let old = lines[from..to].concat();
                if old.trim().is_empty() || text.matches(&old).count() != 1 {
                    continue;
                }
                let added = ["\n".to_owned(), format!("{comment} note {edit_no}\n")]
                    [random.below(2)]
                .repeat(1 + random.below(2));
                let new = [&lines[from..at].concat(), &added, &lines[at..to].concat()]
                    .map(String::as_str)
                    .concat();
                let wanted = text.replacen(&old, &new, 1);
                if repo.step(tx, &edit(path, &old, &new)).is_ok() {
                    accepted += 1;
                    text = wanted;
                }
                let view = repo.view(tx, path).unwrap();
                assert_eq!(view.trim_end(), text.trim_end(), "{old:?} -> {new:?}");
            }
            if text != start {
                repo.commit(tx).unwrap();
                let bytes = repo.bytes(path).unwrap();
                assert_eq!(bytes.trim_end(), text.trim_end());
            }
        }
        assert!(accepted > 60, "{path}: only {accepted} edits were accepted");
    }
}

/// Failing before the fix: the import was edited and the other place, which belongs to no symbol,
/// was not mentioned.
#[test]
fn an_import_edit_that_also_fits_elsewhere_is_refused() {
    let adapter = RustAdapter::default();
    let text = "//! use c::d;\n\nuse a::b;\nuse c::d;\n\nfn f() {}\n\n// use a::b;\n";
    for (old, new, lines) in [
        ("use c::d;", "use c::e;", ["a.rs:1:", "a.rs:4:"]),
        ("use a::b;\n", "use a::c;\n", ["a.rs:3:", "a.rs:8:"]),
    ] {
        let mut repo = Repo::new(&adapter, "a.rs", text);
        let tx = repo.begin();
        assert_eq!(repo.view(tx, "a.rs").as_deref(), Some(text));
        assert_eq!(text.matches(old).count(), 2);
        let error = repo.step(tx, &edit("a.rs", old, new)).unwrap_err();
        assert!(error.contains("more than one place"), "{error}");
        assert!(lines.iter().all(|line| error.contains(line)), "{error}");
        assert_eq!(repo.view(tx, "a.rs").as_deref(), Some(text));
    }
    // Both imports together have one place.
    let mut repo = Repo::new(&adapter, "a.rs", text);
    let tx = repo.begin();
    let (old, new) = ("use a::b;\nuse c::d;\n", "use a::c;\nuse c::d;\n");
    repo.step(tx, &edit("a.rs", old, new)).unwrap();
    assert_eq!(repo.view(tx, "a.rs"), Some(text.replace(old, new)));
}

const JOINED: &str = "\
import os


def f(a, b):
    if a:
        return b
    return a


class K:
    x = 1

    def m(self, a, b):
        return a + b

    def n(self):
        return 2


def g():
    return 1
";

/// [`JOINED`] as it was written, before an adapter put each signature on one line.
const WRAPPED: &str = "\
import os


def f(
    a,
    b
):
    if a:
        return b
    return a


class K:
    x = 1

    def m(
        self, a,
        b
    ):
        return a + b

    def n(self):
        return 2


def g():
    return 1
";

/// Failing before the fix: "cannot be spliced without replacing untouched source bytes".
#[test]
fn symbols_stored_in_another_layout_can_be_edited() {
    let adapter = PyAdapter::new();
    let signature = ("def f(a, b):", "def f(a, b, c):");
    let written = "def f(\n    a,\n    b\n):";
    for (old, new, wanted) in [
        (
            "        return b\n",
            "        return b\n    if b:\n        return b\n",
            None,
        ),
        ("    return a\n\n\nclass", "    return -a\n\n\nclass", None),
        ("        return a + b", "        return 7", None),
        ("        return 2", "        return 3", None),
        ("    x = 1\n", "    x = 1\n    y = 1\n", None),
        ("def g():\n    return 1", "def g():\n    return 9", None),
        (
            signature.0,
            signature.1,
            Some(WRAPPED.replace(written, signature.1)),
        ),
    ] {
        let mut repo = Repo::stored_as(&adapter, "a.py", WRAPPED, JOINED);
        let tx = repo.begin();
        if let Err(error) = repo.step(tx, &edit("a.py", old, new)) {
            assert!(old.contains("class"), "{old:?}: {error}");
            continue;
        }
        let preview = repo.call("preview_tx", json!({ "tx_id": tx })).unwrap();
        assert_eq!(preview["would_commit"], true, "{old:?}: {preview}");
        repo.commit(tx).unwrap();
        let wanted = wanted.unwrap_or_else(|| {
            assert_eq!(WRAPPED.matches(old).count(), 1, "{old:?}");
            WRAPPED.replace(old, new)
        });
        assert_eq!(repo.bytes("a.py"), Some(wanted), "{old:?}");
    }
}

/// Failing before the fix: the dry run promised a commit that was then refused.
#[test]
fn a_dry_run_reports_that_the_bytes_cannot_be_kept() {
    let adapter = PyAdapter::new();
    let text = WRAPPED.replace("    a,\n", "    a,  # first\n");
    let mut repo = Repo::stored_as(&adapter, "a.py", &text, JOINED);
    let tx = repo.begin();
    let step = edit("a.py", "        return b\n", "        return -b\n");
    repo.step(tx, &step).unwrap();
    let head = repo.store.get_ref("main").unwrap();
    let preview = repo.call("preview_tx", json!({ "tx_id": tx })).unwrap();
    assert_eq!(preview["would_commit"], false, "{preview}");
    let blockers = preview["blockers"].to_string();
    assert!(
        blockers.contains("a.py") && blockers.contains("exact native source bytes"),
        "{blockers}"
    );
    let problems = preview["problems"].to_string();
    assert!(problems.contains("exact native source bytes"), "{problems}");
    let refused = repo.commit(tx).unwrap_err();
    assert!(refused.contains("exact native source bytes"), "{refused}");
    assert_eq!(repo.store.get_ref("main").unwrap(), head);
    assert_eq!(repo.bytes("a.py"), Some(text));
}

/// An adapter whose symbols are stored between the headers and the ends of the blocks around them,
/// which the file has once for all symbols in them. A symbol is one line, `run NAME`, and a header
/// is `in NAME`.
struct Nested(TextAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for Nested => |this| this.0;

    fn parse_in_memory(&self, path: &str, text: &str) -> Result<Snapshot, InMemoryParseError> {
        let mut snapshot = self.0.parse_in_memory(path, text)?;
        let (_, whole) = snapshot.symbols.pop_first().unwrap();
        let container = snapshot.containers.values_mut().next().unwrap();
        container.members.clear();
        let mut headers: Vec<&str> = Vec::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with("in ") {
                headers.push(line);
            } else if line == "end" {
                headers.pop();
            } else if let Some(name) = line.strip_prefix("run ") {
                let mut symbol = whole.clone();
                symbol.symbol_id = format!("sym_{name}");
                name.clone_into(&mut symbol.display_name);
                symbol.order_rank = u64::try_from(container.members.len()).unwrap();
                let mut lines = headers.clone();
                lines.push(line);
                lines.extend(headers.iter().map(|_| "end"));
                symbol.body = lines.join("\n");
                symbol.rehash();
                container.members.push(symbol.symbol_id.clone());
                snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
            }
        }
        Ok(snapshot)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let container = snapshot.containers.get(container_id).ok_or("no file")?;
        let (mut text, mut map) = (String::new(), Vec::new());
        let mut open: Vec<&str> = Vec::new();
        for id in &container.members {
            let body = &snapshot.symbols.get(id).ok_or("no symbol")?.body;
            let run = body.lines().position(|line| line.starts_with("run"));
            let run = run.ok_or("no run line")?;
            let headers: Vec<&str> = body.lines().take(run).collect();
            let shared = headers.iter().zip(&open).take_while(|(a, b)| a == b).count();
            for depth in (shared..open.len()).rev() {
                text.extend(["  ".repeat(depth).as_str(), "end\n"]);
            }
            if !text.is_empty() {
                text.push('\n');
            }
            for (depth, header) in headers.iter().enumerate().skip(shared) {
                text.extend(["  ".repeat(depth).as_str(), header, "\n"]);
            }
            text.push_str(&"  ".repeat(headers.len()));
            let start_byte = text.len();
            text.extend([body.lines().nth(run).unwrap_or_default(), "\n"]);
            map.push(SymbolMapEntry {
                start_byte,
                end_byte: text.len() - 1,
                symbol_id: Some(id.clone()),
                line_offset: 1,
            });
            open = headers;
        }
        for depth in (0..open.len()).rev() {
            text.extend(["  ".repeat(depth).as_str(), "end\n"]);
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(container.path_meta.clone(), text)]),
            maps: BTreeMap::from([(container.path_meta.clone(), map)]),
        })
    }
}

/// Failing before the fix: the comment was joined to the header above the one it was written over,
/// and that block closed early.
#[test]
fn an_edit_around_nested_blocks_reads_as_written_or_is_refused() {
    let adapter = Nested(TextAdapter::new());
    let two = "in b\n  run k\n\n  in d\n    run kk\n  end\nend\n";
    let three = "in b\n  run k\n\n  in d\n    in e\n      run kk\n    end\n  end\nend\n";
    let deep = "in a\n  in b\n    in c\n      run kk\n    end\n  end\nend\n";
    let mut made = 0;
    for text in [two, three, deep] {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        for from in 0..lines.len() {
            for to in from + 1..=lines.len() {
                let whole = lines[from..to].concat();
                for old in [whole.as_str(), whole.trim(), whole.trim_end()] {
                    let new = [
                        format!("-- why\n{old}"),
                        format!("-- why\n\n{}", old.trim_start()),
                        old.replacen("run kk", "run  kk", 1),
                        old.replacen("in d", "in dd", 1),
                        old.replacen("end", "", 1),
                    ];
                    for new in new.iter().filter(|new| !old.is_empty() && *new != old) {
                        let mut repo = Repo::new(&adapter, "a.txt", text);
                        let tx = repo.begin();
                        let step = edit("a.txt", old, new);
                        let staged = repo.step(tx, &step);
                        let view = repo.view(tx, "a.txt").unwrap();
                        if staged.is_err() {
                            assert_eq!(view, text, "{step}");
                            continue;
                        }
                        made += 1;
                        assert_eq!(text.matches(old).count(), 1, "{step}");
                        assert_eq!(view, text.replacen(old, new, 1), "{step}");
                        if repo.commit(tx).is_ok() {
                            assert_eq!(repo.bytes("a.txt"), Some(view), "{step}");
                        }
                    }
                }
            }
        }
    }
    assert!(made > 0);
}

/// Failing before the fix: the view does not show the blank lines at the end of a Python file, so
/// that an edit there was accepted and its blank lines dropped, and others moved.
#[test]
fn blank_lines_at_the_ends_of_a_file_are_kept_or_the_edit_is_refused() {
    let adapter = PyAdapter::new();
    let class = "class A:\n    a = 1\n\n    def m(self):\n        return 1\n    # end\n";
    let bodies = [
        "Z = 6\n",
        "def f():\n    return 2\n",
        class,
        "import os\n\nX = 1\n",
    ];
    let (mut made, mut refused) = (0, 0);
    for body in bodies {
        for (above, below) in [("", ""), ("", "\n"), ("\n", "\n\n"), ("\n\n", "   \n\n")] {
            for crlf in [false, true] {
                let eol = |text: &str| {
                    let eol = if crlf { "\r\n" } else { "\n" };
                    text.replace('\n', eol)
                };
                let text = eol(&[above, body, below].concat());
                let (first, last) = (body.lines().next().unwrap(), body.lines().last().unwrap());
                for (line, added) in [
                    (first, format!("# c\n{first}")),
                    (first, format!("\n{first}")),
                    (last, format!("{last}\n# c")),
                    (last, format!("{last}\n")),
                    (last, format!("{last}\n\n# c")),
                    (last, format!("{last}\n\n\n")),
                ] {
                    for (old, new) in [
                        (line.to_owned(), added.clone()),
                        (format!("{line}\n"), format!("{added}\n")),
                    ] {
                        let (old, new) = (eol(&old), eol(&new));
                        if text.matches(&old).count() != 1 {
                            continue;
                        }
                        let mut repo = Repo::new(&adapter, "a.py", &text);
                        let mut plain = text.clone();
                        // Add the lines, and take them away again.
                        for (old, new) in [(&old, &new), (&new, &old)] {
                            let tx = repo.begin();
                            if repo.step(tx, &edit("a.py", old, new)).is_err() {
                                refused += 1;
                                break;
                            }
                            plain = plain.replacen(old.as_str(), new, 1);
                            repo.commit(tx).unwrap();
                            made += 1;
                            assert_eq!(
                                repo.bytes("a.py").as_ref(),
                                Some(&plain),
                                "{old:?} {new:?} {text:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(made > refused, "{made} made, {refused} refused");
}
