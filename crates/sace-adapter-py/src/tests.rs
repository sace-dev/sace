#![allow(clippy::expect_used, reason = "unit test suite")]

use crate::{LANGUAGE, PyAdapter, extract, resolve};
use sace_engine::{CompatClass, LanguageAdapter};
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolVersion};

fn fixture(files: &[(&str, &str)]) -> Snapshot {
    let mut snapshot = extract::import_texts(files.iter().copied()).unwrap();
    resolve::link(None, &mut snapshot, &std::collections::BTreeSet::new());
    snapshot
}

fn symbol<'a>(snapshot: &'a Snapshot, path: &str, name: &str) -> &'a SymbolVersion {
    let container = snapshot
        .containers
        .values()
        .find(|container| container.path_meta == path)
        .expect("container");
    snapshot
        .live_symbols()
        .map(|(_, symbol)| symbol)
        .find(|symbol| symbol.container_id == container.container_id && symbol.display_name == name)
        .expect(name)
}

#[test]
fn projection_is_byte_exact_on_modern_python() {
    let source = concat!(
        "#!/usr/bin/env python3\r\n",
        "# coding=utf-8\r\n",
        "\"\"\"Module doc\"\"\"\r\n",
        "import sys  # keep\r\n",
        "\r\n",
        "# Generic alias\r\n",
        "type Result[T = int] = tuple[T, str]\r\n",
        "TOTAL: int = 5; LABEL = 'café'\r\n",
        "sys.path.insert(0, '.')\r\n",
        "from helpers import convert\r\n",
        "\r\n",
        "@decorate\r\n",
        "class Box[T]:\r\n",
        "    \"\"\"Container doc.\"\"\"\r\n",
        "    field: T\r\n",
        "    @classmethod\r\n",
        "    async def create[U](cls, value: U, /) -> T:\r\n",
        "        \"\"\"Construct a box.\"\"\"\r\n",
        "        return convert(t\"result {value}\")  # keep\r\n",
        "    value = 3",
    );
    let snapshot = fixture(&[
        ("script.py", source),
        ("helpers.py", "def convert(item): return item\n"),
    ]);
    let alias = symbol(&snapshot, "script.py", "Result");
    assert_eq!(alias.kind, "type_alias");
    assert_eq!(
        alias.contract.surface,
        "type Result[T = int] = tuple[T, str]"
    );
    let parent = symbol(&snapshot, "script.py", "Box");
    assert_eq!(parent.doc, "Container doc.");
    assert!(
        parent
            .contract
            .surface
            .contains("    @classmethod\n    async def create[U]")
    );
    let method = symbol(&snapshot, "script.py", "create");
    assert_eq!(method.kind, "async_method");
    assert_eq!(method.doc, "Construct a box.");
    assert_eq!(method.parent_id.as_ref(), Some(&parent.symbol_id));
    let projected = PyAdapter::new()
        .project_container(&snapshot, &parent.container_id)
        .expect("projection");
    assert_eq!(projected.files["script.py"], source);
    let entries = &projected.maps["script.py"];
    let mapping = entries
        .iter()
        .find(|entry| entry.symbol_id.as_deref() == Some(&method.symbol_id))
        .expect("method map");
    assert_eq!(&source[mapping.start_byte..mapping.end_byte], method.body);
    assert!(
        entries
            .windows(2)
            .all(|pair| pair[0].end_byte == pair[1].start_byte)
    );
}

#[test]
fn broken_module_preserves_source_and_recovers_next_declaration() {
    let source = concat!(
        "\u{feff}BEFORE = 1\n",
        "broken = @\n",
        "def later():\n",
        "    return BEFORE",
    );
    let snapshot = fixture(&[("broken.py", source)]);
    let later = symbol(&snapshot, "broken.py", "later");
    assert!(
        snapshot
            .live_symbols()
            .any(|(_, symbol)| symbol.kind == "unparsed")
    );
    let projection = PyAdapter::new()
        .project_container(&snapshot, &later.container_id)
        .expect("projection");
    assert_eq!(projection.files["broken.py"], source);
}

#[test]
fn projected_method_edits_replace_only_child_bytes() {
    let source = concat!(
        "class Value:\n",
        "    def read(self):\n",
        "        return 42\n",
        "    tag = 8\n",
    );
    let mut snapshot = fixture(&[("value.py", source)]);
    let method = symbol(&snapshot, "value.py", "read");
    let id = method.symbol_id.clone();
    let container = method.container_id.clone();
    snapshot.symbols.get_mut(&id).expect("method").body =
        "    def read(self):\n        return 83".into();
    let adapter = PyAdapter::new();
    let edited = adapter
        .project_container(&snapshot, &container)
        .expect("projection");
    let expected = source.replace("42", "83");
    assert_eq!(edited.files["value.py"], expected);

    let class_id = symbol(&snapshot, "value.py", "Value").symbol_id.clone();
    let class = snapshot.symbols.get_mut(&class_id).expect("class");
    class.body = class.body.replace("\n    tag", "    tag");
    let edited = adapter
        .project_container(&snapshot, &container)
        .expect("projection");
    assert_eq!(edited.files["value.py"], expected);
}

#[test]
fn links_calls_types_packages_and_late_imports() {
    let source = concat!(
        "import sys\n",
        "sys.path.extend([])\n",
        "from .lib import Item as ItemAlias\n",
        "from . import lib as local\n",
        "\n",
        "def example(value: ItemAlias):\n",
        "    return local.convert(value)\n",
        "class Box(ItemAlias):\n",
        "    def read(self):\n",
        "        return self.convert()\n",
        "    def convert(self):\n",
        "        return example(None)\n",
        "def shadows(local):\n",
        "    return local.convert(None)\n",
    );
    let snapshot = fixture(&[
        ("pkg/__init__.py", ""),
        (
            "pkg/lib.py",
            "class Item: pass\ndef convert(value): return value\n",
        ),
        ("pkg/main.py", source),
    ]);
    let example = symbol(&snapshot, "pkg/main.py", "example");
    let convert = symbol(&snapshot, "pkg/lib.py", "convert");
    let item = symbol(&snapshot, "pkg/lib.py", "Item");
    let boxed = symbol(&snapshot, "pkg/main.py", "Box");
    let read = symbol(&snapshot, "pkg/main.py", "read");
    let method = symbol(&snapshot, "pkg/main.py", "convert");
    let adapter = PyAdapter::new();
    assert!(example.refs.contains(&DependencyEdge {
        to: convert.symbol_id.clone(),
        kind: EdgeKind::Calls
    }));
    assert!(example.refs.contains(&DependencyEdge {
        to: item.symbol_id.clone(),
        kind: EdgeKind::TypeRef
    }));
    assert!(boxed.refs.contains(&DependencyEdge {
        to: item.symbol_id.clone(),
        kind: EdgeKind::Extends
    }));
    assert!(read.refs.contains(&DependencyEdge {
        to: method.symbol_id.clone(),
        kind: EdgeKind::Calls
    }));
    assert!(symbol(&snapshot, "pkg/main.py", "shadows").refs.is_empty());
    let late_import = symbol(&snapshot, "pkg/main.py", "__import_2");
    assert!(example.refs.contains(&DependencyEdge {
        to: late_import.symbol_id.clone(),
        kind: EdgeKind::References
    }));
    assert!(
        adapter
            .impacted(&snapshot, &method.symbol_id)
            .contains(&read.symbol_id)
    );
    assert!(
        adapter
            .impacted(&snapshot, &method.symbol_id)
            .contains(&boxed.symbol_id)
    );
    let order = &snapshot.containers[&example.container_id].dep_order;
    assert_eq!(
        order.first().map(|entry| entry.side_effect_only),
        Some(true)
    );
    assert!(
        order
            .iter()
            .any(|entry| entry.container_id == convert.container_id)
    );
}

#[test]
fn rename_preserves_locals_arguments_attributes_and_literal_text() {
    let source = concat!(
        "def old():\n",
        "    # old\n",
        "    first = f'old {old()}'\n",
        "    def inner(old):\n",
        "        return old()\n",
        "    return other.old(old=old()), [old for old in old()]\n",
    );
    let adapter = PyAdapter::new();
    let (renamed, count) = adapter
        .rename_symbol_body(LANGUAGE, source, "old", "new", true)
        .expect("rename");
    let expected = concat!(
        "def new():\n",
        "    # old\n",
        "    first = f'old {new()}'\n",
        "    def inner(old):\n",
        "        return old()\n",
        "    return other.old(old=new()), [old for old in new()]\n",
    );
    assert_eq!(renamed, expected);
    assert_eq!(count, 4);
    assert!(
        adapter
            .rename_symbol_body(
                LANGUAGE,
                "def caller(new): return old()\n",
                "old",
                "new",
                false
            )
            .is_err()
    );
    let (renamed, count) = adapter
        .rename_symbol_body(
            LANGUAGE,
            "from mod import old as kept\n",
            "old",
            "new",
            false,
        )
        .expect("import rename");
    assert_eq!(
        (renamed.as_str(), count),
        ("from mod import new as kept\n", 1)
    );
}

#[test]
fn classifies_cursor_visible_python_signature_changes() {
    let adapter = PyAdapter::new();
    let contract = |source| {
        adapter
            .parse_symbol(source)
            .expect("parse")
            .contract
            .expect("contract")
    };
    let previous = contract("async def read[T](x: T, /, *, flag: bool = False) -> T: return x\n");
    let compatible =
        contract("async def read[T](x: T, /, extra=1, *, flag: bool = False) -> T: return x\n");
    let breaking = contract("async def read[T](x: T, /, *, flag: bool) -> T: return x\n");
    assert_eq!(
        adapter.classify_compat(&previous, &compatible),
        CompatClass::Compatible
    );
    assert_eq!(
        adapter.classify_compat(&previous, &breaking),
        CompatClass::Breaking
    );
    assert_eq!(
        adapter.classify_compat(&previous, &previous),
        CompatClass::Identical
    );
}

#[test]
fn projection_does_not_treat_string_content_as_an_anchor() {
    // Text that LOOKS like the retired per-method placeholder (built at runtime so production
    // grep stays clean) is plain class text: kept literally, never treated as a slot.
    let lookalike = format!(
        "    pass  # sace:{}=sym_py_record__Record__read\n",
        "python-method"
    );
    let source = format!(
        "class Record:\n    text = '''\n{lookalike}'''\n    def read(self):\n        return self.text"
    );
    let snapshot = fixture(&[("record.py", &source)]);
    let record = symbol(&snapshot, "record.py", "Record");
    assert_eq!(
        record.body,
        format!("class Record:\n    text = '''\n{lookalike}'''\n")
    );
    let projected = PyAdapter::new()
        .project_container(&snapshot, &record.container_id)
        .expect("projection");
    assert_eq!(projected.files["record.py"], source);
}

const PILLARS: &str = concat!(
    "\"\"\"Pillars.\"\"\"\n",
    "from dataclasses import dataclass\n",
    "\n",
    "\n",
    "@dataclass(frozen=True)\n",
    "class Spec:\n",
    "    \"\"\"One pillar.\"\"\"\n",
    "\n",
    "    key: str\n",
    "    title: str = 'x'\n",
    "\n",
    "    # Rendering.\n",
    "    @property\n",
    "    def label(self) -> str:\n",
    "        return self.title  # shown\n",
    "\n",
    "    weight = 1.0\n",
    "\n",
    "    async def load(self):\n",
    "        return self.key\n",
    "\n",
    "\n",
    "SPECS = (Spec('a'),)\n",
);

#[test]
fn class_body_holds_only_its_own_text_and_methods_are_slotted() {
    let snapshot = fixture(&[("pillars.py", PILLARS)]);
    let spec = symbol(&snapshot, "pillars.py", "Spec");
    // No placeholder of any kind: the class keeps its own statements, comments and spacing.
    assert_eq!(
        spec.body,
        concat!(
            "@dataclass(frozen=True)\n",
            "class Spec:\n",
            "    \"\"\"One pillar.\"\"\"\n",
            "\n",
            "    key: str\n",
            "    title: str = 'x'\n",
            "\n",
            "    # Rendering.\n",
            "\n",
            "\n",
            "    weight = 1.0\n",
            "\n",
            "\n",
            "\n",
            "\n",
        )
    );
    let label = symbol(&snapshot, "pillars.py", "label");
    let load = symbol(&snapshot, "pillars.py", "load");
    assert_eq!(
        label.body,
        "    @property\n    def label(self) -> str:\n        return self.title  # shown"
    );
    assert_eq!(
        load.body,
        "    async def load(self):\n        return self.key"
    );
    assert!(sace_host::is_slot_rank(label.order_rank));
    assert!(sace_host::is_slot_rank(load.order_rank));
    assert!(label.order_rank < load.order_rank);
    let adapter = PyAdapter::new();
    let projected = adapter
        .project_container(&snapshot, &spec.container_id)
        .expect("projection");
    assert_eq!(projected.files["pillars.py"], PILLARS);
    // Fixed point: importing the projection gives the same symbols.
    let again = fixture(&[("pillars.py", &projected.files["pillars.py"])]);
    let hashes = |snap: &Snapshot| -> Vec<(String, String)> {
        snap.live_symbols()
            .map(|(id, sv)| (id.clone(), sv.version_hash.clone()))
            .collect()
    };
    assert_eq!(hashes(&again), hashes(&snapshot));
}

#[test]
fn editing_the_class_header_or_adding_fields_keeps_methods_in_place() {
    let mut snapshot = fixture(&[("pillars.py", PILLARS)]);
    let spec_id = symbol(&snapshot, "pillars.py", "Spec").symbol_id.clone();
    let container = symbol(&snapshot, "pillars.py", "Spec").container_id.clone();
    let edit = |text: &str| {
        text.replace(
            "@dataclass(frozen=True)\nclass Spec:",
            "@dataclass\nclass Spec(Base):",
        )
        .replace("    key: str\n", "    slug: str\n    key: str\n")
        .replace(
            "    title: str = 'x'\n",
            "    title: str = 'x'\n    extra: int = 0\n",
        )
    };
    let spec = snapshot.symbols.get_mut(&spec_id).expect("class");
    spec.body = edit(&spec.body);
    let projected = PyAdapter::new()
        .project_container(&snapshot, &container)
        .expect("projection");
    assert_eq!(projected.files["pillars.py"], edit(PILLARS));
}

#[test]
fn created_methods_land_inside_the_class_and_deleted_ones_leave_valid_code() {
    let mut snapshot = fixture(&[("pillars.py", PILLARS)]);
    let load = symbol(&snapshot, "pillars.py", "load").clone();
    // A method created later carries no slot rank: appended at the end of the class suite.
    let mut created = load.renamed("reset");
    created.symbol_id = "sym_py_created_reset".into();
    created.body = "    def reset(self):\n        return None".into();
    created.order_rank = 1;
    created.rehash();
    let container = created.container_id.clone();
    snapshot
        .containers
        .get_mut(&container)
        .expect("container")
        .members
        .push(created.symbol_id.clone());
    snapshot.symbols.insert(created.symbol_id.clone(), created);
    // And `label` is deleted.
    let label = symbol(&snapshot, "pillars.py", "label").symbol_id.clone();
    snapshot.symbols.get_mut(&label).expect("label").alive = false;
    let adapter = PyAdapter::new();
    let projected = adapter
        .project_container(&snapshot, &container)
        .expect("projection");
    assert_eq!(
        projected.files["pillars.py"],
        PILLARS
            // The deleted method's lines go; the line break that ended them stays.
            .replace(
                "    @property\n    def label(self) -> str:\n        return self.title  # shown",
                ""
            )
            .replace(
                "        return self.key\n",
                "        return self.key\n\n    def reset(self):\n        return None\n"
            )
    );
    adapter
        .validate_scoped(&snapshot, &snapshot.symbols.keys().cloned().collect())
        .expect("projected module validates");
}

#[test]
fn finds_calls_through_function_local_imports() {
    let snapshot = fixture(&[
        ("lib.py", "def read(): return 9\n"),
        (
            "user.py",
            "def run():\n    from lib import read\n    return read()\n",
        ),
    ]);
    let run = symbol(&snapshot, "user.py", "run");
    let read = symbol(&snapshot, "lib.py", "read");
    assert!(run.refs.contains(&DependencyEdge {
        to: read.symbol_id.clone(),
        kind: EdgeKind::Calls,
    }));
    let (edited, count) = PyAdapter::new()
        .rename_symbol_body(LANGUAGE, &run.body, "read", "fetch", false)
        .expect("local import rename");
    assert_eq!(
        (edited.as_str(), count),
        (
            "def run():\n    from lib import fetch\n    return fetch()\n",
            2
        )
    );
}

#[test]
fn method_signature_changes_refresh_class_contract() {
    let snapshot = fixture(&[(
        "record.py",
        "class Record:\n    def read(self):\n        return 1\n",
    )]);
    let mut changed = symbol(&snapshot, "record.py", "read").clone();
    let class = symbol(&snapshot, "record.py", "Record");
    changed.body = "    def read(self, count: int = 1):\n        return count".to_string();
    let writes = std::collections::BTreeMap::from([(changed.symbol_id.clone(), changed)]);
    let derived = PyAdapter::new().compute_derived_writes(&snapshot, &writes);
    assert!(
        derived[&class.symbol_id]
            .contract
            .surface
            .contains("def read(self, count: int = 1): ...")
    );
}

#[test]
fn extracts_python_boundary_contracts() {
    let snapshot = fixture(&[(
        "service.py",
        concat!(
            "@api.get('/record/{record_id}')\n",
            "def find(record_id):\n",
            "    \"\"\"SELECT * FROM prose_only\"\"\"\n",
            "    stage = os.environ['APP_STAGE']\n",
            "    return run_sql('SELECT * FROM records JOIN owners ON owners.id = records.owner')\n",
        ),
    )]);
    let contract = &symbol(&snapshot, "service.py", "find").contract.surface;
    assert!(contract.contains("provides http:GET:/record/{record_id}"));
    assert!(contract.contains("consumes env:APP_STAGE"));
    assert!(contract.contains("consumes sql:table:records"));
    assert!(contract.contains("consumes sql:table:owners"));
    assert!(!contract.contains("prose_only"));
}

#[test]
fn partial_import_preserves_ids_for_colliding_path_slugs() {
    let directory = sace_host::ScratchDir::new("sace-py-test").expect("temporary repository");
    let root = directory.path();
    std::fs::create_dir(root.join("a")).expect("nested directory");
    std::fs::write(root.join("a/b.py"), "VALUE = 1\n").expect("nested module");
    std::fs::write(root.join("a_b.py"), "VALUE = 2\n").expect("flat module");
    let root = root.to_str().expect("UTF-8 path");
    let adapter = PyAdapter::new();
    let complete = adapter.import_repo(root).expect("complete import");
    let partial = adapter
        .import_files(root, &["a_b.py".to_string()])
        .expect("partial import");
    assert_eq!(partial.containers.len(), 1);
    assert_eq!(
        symbol(&partial, "a_b.py", "VALUE").symbol_id,
        symbol(&complete, "a_b.py", "VALUE").symbol_id,
    );
}

#[test]
fn rename_updates_explicit_global_assignments() {
    let source = "def set_value():\n    global old\n    old = old + 1\n    del old\n";
    let (renamed, count) = PyAdapter::new()
        .rename_symbol_body(LANGUAGE, source, "old", "new", false)
        .expect("global rename");
    assert_eq!(
        renamed,
        "def set_value():\n    global new\n    new = new + 1\n    del new\n",
    );
    assert_eq!(count, 4);
}

#[test]
fn projection_separates_legacy_imports_and_declarations() {
    let source = concat!(
        "import dataclasses\n",
        "from dataclasses import dataclass\n",
        "def first(): return dataclasses.MISSING;\n",
        "def second(): return dataclass",
    );
    let mut snapshot = fixture(&[("legacy.py", source)]);
    let container_id = symbol(&snapshot, "legacy.py", "first").container_id.clone();
    let container = snapshot
        .containers
        .get_mut(&container_id)
        .expect("container");
    container.external_imports = vec![
        "import dataclasses".into(),
        "from dataclasses import dataclass".into(),
    ];
    container.rehash();
    for symbol in snapshot.symbols.values_mut() {
        symbol.body = symbol.body.trim_end_matches('\n').into();
        symbol.rehash();
    }
    let adapter = PyAdapter::new();
    let projected = adapter
        .project_container(&snapshot, &container_id)
        .expect("projection");
    assert_eq!(projected.files["legacy.py"], source);
    adapter
        .validate_scoped(&snapshot, &snapshot.symbols.keys().cloned().collect())
        .expect("projected legacy module validates");
}

#[test]
fn projection_appends_authored_symbol_to_imported_module() {
    let mut snapshot = fixture(&[("authored.py", "def first(): return 1")]);
    let mut authored = symbol(&snapshot, "authored.py", "first").renamed("second");
    authored.symbol_id = "sym_authored".into();
    authored.body = "def second(): return first()".into();
    authored.source_line = None;
    authored.order_rank += 1;
    authored.rehash();
    let container_id = authored.container_id.clone();
    let container = snapshot
        .containers
        .get_mut(&container_id)
        .expect("container");
    container.members.push(authored.symbol_id.clone());
    container.rehash();
    snapshot
        .symbols
        .insert(authored.symbol_id.clone(), authored);
    let adapter = PyAdapter::new();
    let projected = adapter
        .project_container(&snapshot, &container_id)
        .expect("projection");
    // Issue #283: an authored top-level `def` is set off PEP 8 style (two blank lines) and the
    // file ends in exactly one line break.
    assert_eq!(
        projected.files["authored.py"],
        "def first(): return 1\n\n\ndef second(): return first()\n"
    );
    adapter
        .validate_scoped(&snapshot, &snapshot.symbols.keys().cloned().collect())
        .expect("projected module with an authored symbol validates");
}

#[test]
fn projection_is_byte_exact_with_or_without_final_newline() {
    for ending in ["", "\r\n"] {
        let source = format!(
            "\u{feff}import sys; import os; FIRST = 1; SECOND = 2\r\n\
             class Record:\r\n    def read(self): return SECOND  # keep{ending}"
        );
        let snapshot = fixture(&[("record.py", &source)]);
        let record = symbol(&snapshot, "record.py", "Record");
        let projected = PyAdapter::new()
            .project_container(&snapshot, &record.container_id)
            .expect("projection");
        assert_eq!(projected.files["record.py"], source);
    }
}

#[test]
fn python_stubs_import_and_resolve_in_full_and_partial_imports() {
    let directory = sace_host::ScratchDir::new("sace-py-test").expect("temporary repository");
    let root = directory.path();
    std::fs::write(root.join("api.pyi"), "def ping() -> int: ...\n").expect("stub");
    std::fs::write(
        root.join("main.py"),
        "from api import ping\n\ndef call():\n    return ping()\n",
    )
    .expect("consumer");
    let root = root.to_str().expect("UTF-8 path");
    let adapter = PyAdapter::new();
    let full = adapter.import_repo(root).expect("full import");
    let stub = symbol(&full, "api.pyi", "ping");
    let call = symbol(&full, "main.py", "call");
    assert!(call.refs.iter().any(|edge| edge.to == stub.symbol_id));

    let partial = adapter
        .import_files(root, &["api.pyi".into()])
        .expect("partial import");
    assert_eq!(
        symbol(&partial, "api.pyi", "ping").symbol_id,
        stub.symbol_id
    );
}

#[test]
fn ambiguous_bare_modules_do_not_link_to_an_arbitrary_file() {
    let snapshot = fixture(&[
        ("a/utils.py", "def work(): return 1\n"),
        ("b/utils.py", "def work(): return 2\n"),
        (
            "packages/example/src/namespace/values.py",
            "def value(): return 3\n",
        ),
        (
            "main.py",
            "from utils import work\nfrom a.utils import work as qualified\nfrom namespace.values import value\n\ndef bare(): return work()\ndef known(): return qualified() + value()\n",
        ),
    ]);
    let a = symbol(&snapshot, "a/utils.py", "work");
    let b = symbol(&snapshot, "b/utils.py", "work");
    let bare = symbol(&snapshot, "main.py", "bare");
    assert!(
        bare.refs
            .iter()
            .all(|edge| edge.to != a.symbol_id && edge.to != b.symbol_id),
        "{:?}",
        bare.refs
    );
    let known = symbol(&snapshot, "main.py", "known");
    assert!(known.refs.iter().any(|edge| edge.to == a.symbol_id));
    let value = symbol(
        &snapshot,
        "packages/example/src/namespace/values.py",
        "value",
    );
    assert!(known.refs.iter().any(|edge| edge.to == value.symbol_id));
}

#[test]
fn empty_git_file_list_does_not_fall_back_to_a_walk() {
    let directory = sace_host::ScratchDir::new("sace-py-test").expect("temporary repository");
    let git_root = directory.path();
    assert!(
        sace_host::command("git")
            .args(["init", "-q"])
            .current_dir(git_root)
            .status()
            .expect("Git init")
            .success()
    );
    let root = git_root.join("ignored");
    std::fs::create_dir(&root).expect("registered subdirectory");
    std::fs::write(git_root.join(".gitignore"), "ignored/\n").expect("ignore rule");
    std::fs::write(root.join("private.py"), "VALUE = 1\n").expect("ignored file");
    let adapter = PyAdapter::new();
    let root = root.to_str().expect("UTF-8 path");
    let snapshot = adapter.import_repo(root).expect("Git import");
    assert!(snapshot.containers.is_empty());
    let partial = adapter
        .import_files(root, &["private.py".into()])
        .expect("partial Git import");
    assert!(partial.containers.is_empty());
}

#[test]
fn pyproject_source_roots_resolve_custom_package_layouts() {
    let directory = sace_host::ScratchDir::new("sace-py-test").expect("temporary repository");
    let root = directory.path();
    for (path, text) in [
        (
            "pyproject.toml",
            "[tool.setuptools.package-dir]\n\"\" = \"custom_src\"\nlegacy = \"lib/legacy_impl\"\n\n[tool.pytest.ini_options]\npythonpath = [\"testing\"]\n",
        ),
        ("custom_src/app/core.py", "def run(): return 1\n"),
        ("lib/legacy_impl/api.py", "def old(): return 2\n"),
        ("testing/support/helpers.py", "def helper(): return 3\n"),
        (
            "services/worker/pyproject.toml",
            "[tool.poetry]\npackages = [{ include = \"jobs\", from = \"code\" }]\n\n[tool.hatch.build.targets.wheel]\npackages = [\"pkgs/tasks\"]\n\n[tool.setuptools.packages.find]\nwhere = [\"found\"]\n",
        ),
        (
            "services/worker/code/jobs/queue.py",
            "def enqueue(): return 4\n",
        ),
        (
            "services/worker/pkgs/tasks/beat.py",
            "def tick(): return 5\n",
        ),
        (
            "services/worker/found/extra/mod.py",
            "def more(): return 6\n",
        ),
        (
            "main.py",
            "from app.core import run\nfrom legacy.api import old\nfrom support.helpers import helper\nfrom jobs.queue import enqueue\nfrom tasks.beat import tick\nfrom extra.mod import more\n\ndef call():\n    return run() + old() + helper() + enqueue() + tick() + more()\n",
        ),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, text).expect("fixture file");
    }
    let targets = [
        ("custom_src/app/core.py", "run"),
        ("lib/legacy_impl/api.py", "old"),
        ("testing/support/helpers.py", "helper"),
        ("services/worker/code/jobs/queue.py", "enqueue"),
        ("services/worker/pkgs/tasks/beat.py", "tick"),
        ("services/worker/found/extra/mod.py", "more"),
    ];
    let root = root.to_str().expect("UTF-8 path");
    let adapter = PyAdapter::new();
    let full = adapter.import_repo(root).expect("full import");
    let call = symbol(&full, "main.py", "call");
    for (path, name) in targets {
        let target = symbol(&full, path, name);
        assert!(
            call.refs.iter().any(|edge| edge.to == target.symbol_id),
            "{path}::{name} is unresolved: {:?}",
            call.refs
        );
    }

    // A router snapshot carries `pyproject.toml` files as config containers instead.
    let config = sace_adapter_config::ConfigAdapter
        .import_files(
            root,
            &[
                "pyproject.toml".into(),
                "services/worker/pyproject.toml".into(),
            ],
        )
        .expect("config import");
    let mut view = full.clone();
    view.containers.extend(config.containers);
    view.symbols.extend(config.symbols);
    let (refs, _) = adapter
        .analyze_symbol(&view, symbol(&view, "main.py", "call"))
        .expect("analysis");
    for (path, name) in targets {
        let target = symbol(&view, path, name);
        assert!(
            refs.iter().any(|edge| edge.to == target.symbol_id),
            "{path}::{name} is unresolved through config containers: {refs:?}"
        );
    }
}

/// Project the container at `path` of `snapshot`.
fn project_path(snapshot: &Snapshot, path: &str) -> String {
    let container = snapshot
        .containers
        .values()
        .find(|container| container.path_meta == path)
        .expect("container");
    PyAdapter::new()
        .project_container(snapshot, &container.container_id)
        .expect("projection")
        .files[path]
        .clone()
}

/// `snapshot` with `edit` applied to the container at `path` (rehashed).
fn edit_container(
    snapshot: &mut Snapshot,
    path: &str,
    edit: impl FnOnce(&mut sace_model::Container),
) {
    let container = snapshot
        .containers
        .values_mut()
        .find(|container| container.path_meta == path)
        .expect("container");
    edit(container);
    container.rehash();
}

/// An authored (SACE-created, no `source_line`) top-level symbol appended to `path`.
fn add_authored(snapshot: &mut Snapshot, path: &str, name: &str, kind: &str, body: &str) {
    let template = snapshot
        .symbols
        .values()
        .find(|symbol| symbol.parent_id.is_none())
        .expect("template symbol")
        .clone();
    let container_id = snapshot
        .containers
        .values()
        .find(|container| container.path_meta == path)
        .expect("container")
        .container_id
        .clone();
    let rank = snapshot
        .symbols
        .values()
        .filter(|symbol| symbol.container_id == container_id)
        .map(|symbol| symbol.order_rank)
        .max()
        .unwrap_or_default()
        + 1;
    let mut symbol = template.renamed(name);
    symbol.symbol_id = format!("sym_authored_{name}");
    symbol.kind = kind.into();
    symbol.body = body.into();
    symbol.container_id = container_id.clone();
    symbol.order_rank = rank;
    symbol.source_line = None;
    symbol.alive = true;
    symbol.rehash();
    edit_container(snapshot, path, |container| {
        container.members.push(symbol.symbol_id.clone());
    });
    snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
}

#[test]
fn deleting_the_last_declaration_leaves_no_blank_lines_at_eof() {
    // Issue #283: the previous declaration owns its separator blank lines, which became `\n\n\n`
    // at EOF (`git diff --check`: new blank line at EOF).
    for newline in ["\n", "\r\n"] {
        let source =
            "import os\n\n\ndef keep():\n    return os.sep\n\n\ndef last():\n    return 2\n"
                .replace('\n', newline);
        let mut snapshot = fixture(&[("eof.py", &source)]);
        let last = symbol(&snapshot, "eof.py", "last").symbol_id.clone();
        snapshot.symbols.get_mut(&last).expect("last").alive = false;
        edit_container(&mut snapshot, "eof.py", |container| {
            container.members.retain(|member| *member != last);
        });
        let projected = project_path(&snapshot, "eof.py");
        let expected = "import os\n\n\ndef keep():\n    return os.sep\n".replace('\n', newline);
        assert_eq!(projected, expected);
        let container = &snapshot
            .containers
            .values()
            .find(|container| container.path_meta == "eof.py")
            .expect("container")
            .container_id;
        let map = &PyAdapter::new()
            .project_container(&snapshot, container)
            .expect("projection")
            .maps["eof.py"];
        assert!(
            map.iter().all(|entry| entry.end_byte <= projected.len()),
            "{map:?}"
        );
    }
}

#[test]
fn added_imports_keep_the_docstring_first_and_the_noqa_import_intact() {
    // Issue #283: imports hoisted above the module docstring made `__doc__` None, and a new
    // import landed after the header's blank lines instead of inside the import block.
    let source = concat!(
        "\"\"\"Module graph.\"\"\"\n",
        "from __future__ import annotations\n",
        "\n",
        "import sys\n",
        "\n",
        "sys.path.insert(0, \"x\")\n",
        "from query_split import graph  # noqa: E402\n",
        "\n",
        "\n",
        "def run():\n",
        "    return graph\n",
    );
    let mut snapshot = fixture(&[("scripts/module_graph.py", source)]);
    edit_container(&mut snapshot, "scripts/module_graph.py", |container| {
        container.external_imports.push("import json".into());
        container
            .external_imports
            .push("from __future__ import division".into());
    });
    let projected = project_path(&snapshot, "scripts/module_graph.py");
    assert_eq!(
        projected,
        source
            .replace(
                "annotations\n",
                "annotations\nfrom __future__ import division\n"
            )
            .replace("import sys\n", "import sys\nimport json\n")
    );
}

#[test]
fn an_authored_module_docstring_member_stays_ahead_of_the_imports() {
    let mut snapshot = fixture(&[("doc.py", "X = 1\n")]);
    let x = symbol(&snapshot, "doc.py", "X").symbol_id.clone();
    snapshot.symbols.get_mut(&x).expect("X").alive = false;
    edit_container(&mut snapshot, "doc.py", |container| {
        container.members.clear();
        container.external_imports = vec!["import os".into(), "import sys".into()];
    });
    add_authored(
        &mut snapshot,
        "doc.py",
        "__doc",
        "statement",
        "\"\"\"Doc.\"\"\"\n\n",
    );
    add_authored(
        &mut snapshot,
        "doc.py",
        "run",
        "function",
        "def run():\n    return os, sys\n",
    );
    assert_eq!(
        project_path(&snapshot, "doc.py"),
        "\"\"\"Doc.\"\"\"\nimport os\nimport sys\n\n\ndef run():\n    return os, sys\n"
    );
}

#[test]
fn a_new_stdlib_import_is_grouped_before_third_party_and_local_imports() {
    // Issue #283: `from pathlib import Path` was appended below local imports (and glued to the
    // next statement when the header's line count matched its `source_line`).
    let source = "import os\nimport requests\n\nfrom .graph import build\n\n\ndef run():\n    return build(os.sep, requests)\n";
    let mut snapshot = fixture(&[
        ("pkg/split.py", source),
        ("pkg/graph.py", "def build(*a): return a\n"),
    ]);
    edit_container(&mut snapshot, "pkg/split.py", |container| {
        container
            .external_imports
            .push("from pkg.graph import build as b".into());
        container.external_imports.push("import attr".into());
        container
            .external_imports
            .push("from pathlib import Path".into());
    });
    assert_eq!(
        project_path(&snapshot, "pkg/split.py"),
        "import os\nfrom pathlib import Path\nimport requests\nimport attr\n\nfrom .graph import build\nfrom pkg.graph import build as b\n\n\ndef run():\n    return build(os.sep, requests)\n"
    );
}

#[test]
fn a_new_module_is_laid_out_pep8_style() {
    // Issue #283: authored modules got no (or doubled) blank lines between top-level statements.
    let mut snapshot = fixture(&[("seed.py", "SEED = 1\n")]);
    let seed = symbol(&snapshot, "seed.py", "SEED").symbol_id.clone();
    snapshot.symbols.get_mut(&seed).expect("seed").alive = false;
    edit_container(&mut snapshot, "seed.py", |container| {
        container.members.clear();
        container.external_imports = vec!["import os".into(), "import sys".into()];
    });
    for (name, kind, body) in [
        ("A", "variable", "A = 1\n\n\n"),
        ("B", "variable", "B = 2"),
        ("f", "function", "def f():\n    return A\n\n\n\n"),
        ("C", "class", "class C:\n    x = 1\n"),
        ("D", "variable", "D = 3\n\n"),
    ] {
        add_authored(&mut snapshot, "seed.py", name, kind, body);
    }
    assert_eq!(
        project_path(&snapshot, "seed.py"),
        "import os\nimport sys\n\nA = 1\nB = 2\n\n\ndef f():\n    return A\n\n\nclass C:\n    x = 1\n\n\nD = 3\n"
    );
}

#[test]
fn header_groups_follow_pep8_and_stdlib_lookup_is_exact() {
    use crate::header::{Group, Header, is_stdlib};
    for module in [
        "os",
        "pathlib",
        "__future__",
        "_thread",
        "zoneinfo",
        "asyncio",
    ] {
        assert!(is_stdlib(module), "{module}");
    }
    for module in ["requests", "numpy", "pathlib2", "Os", ""] {
        assert!(!is_stdlib(module), "{module}");
    }
    let local = std::collections::BTreeSet::from(["pkg".to_string()]);
    let header = Header::render(
        &[
            "#!/usr/bin/env python3\n# -*- coding: utf-8 -*-\nimport os\n".into(),
            "\"\"\"Doc.\"\"\"".into(),
            "import pkg.sub".into(),
            "from __future__ import annotations".into(),
        ],
        &local,
    );
    assert_eq!(
        header.text,
        "#!/usr/bin/env python3\n# -*- coding: utf-8 -*-\n\"\"\"Doc.\"\"\"\nfrom __future__ import annotations\nimport os\nimport pkg.sub\n"
    );
    assert_eq!(header.slot(Group::Other), header.text.len());
}

#[test]
fn links_class_receivers_and_super_method_calls() {
    let snapshot = fixture(&[
        ("base.py", "class Base:\n    def run(self): pass\n"),
        (
            "main.py",
            concat!(
                "from base import Base as Parent\n",
                "class Child(Parent):\n",
                "    def start(self): self.helper()\n",
                "    def helper(self): super().run()\n",
                "    @classmethod\n",
                "    def create(cls): cls.build()\n",
                "    @staticmethod\n",
                "    def build(): pass\n",
                "    @staticmethod\n",
                "    def factory(): Child.build()\n",
                "    def shadowed(self, super): super().run()\n",
            ),
        ),
    ]);
    for (caller, path, target) in [
        ("start", "main.py", "helper"),
        ("create", "main.py", "build"),
        ("factory", "main.py", "build"),
        ("helper", "base.py", "run"),
    ] {
        assert!(
            symbol(&snapshot, "main.py", caller)
                .refs
                .contains(&DependencyEdge {
                    to: symbol(&snapshot, path, target).symbol_id.clone(),
                    kind: EdgeKind::Calls,
                }),
            "{caller} -> {target}"
        );
    }
    assert!(
        !symbol(&snapshot, "main.py", "shadowed")
            .refs
            .iter()
            .any(|edge| { edge.to == symbol(&snapshot, "base.py", "run").symbol_id })
    );
}

#[test]
fn import_is_identical_across_worker_counts() {
    // Give each test process its own environment.
    const CHILD: &str = "SACE_IMPORT_DETERMINISM_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let content = "from base import value\n\ndef twin():\n    return value()\n";
        let mut sources = vec![
            ("base.py".to_owned(), "def value(): return 1\n"),
            ("a-b.py".to_owned(), content),
            ("a_b.py".to_owned(), content),
        ];
        sources.extend((0..9).map(|i| (format!("module_{i}.py"), content)));
        let borrowed: Vec<_> = sources
            .iter()
            .map(|(path, text)| (path.as_str(), *text))
            .collect();
        let snapshot = fixture(&borrowed);
        assert_eq!(snapshot.containers.len(), 12);
        println!("snapshot: {snapshot:?}");
        return;
    }
    let run = |jobs: &str| {
        let output = sace_host::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::import_is_identical_across_worker_counts",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SACE_IMPORT_JOBS", jobs)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("snapshot: "))
            .unwrap()
            .to_owned()
    };
    assert_eq!(run("1"), run("4"));
}
