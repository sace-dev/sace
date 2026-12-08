//! Discovery, import (`build_file`) and lossless projection (owner: HCL agent 37).
//!
//! Seam contract used by `lib.rs`:
//! - [`discover`] lists every HCL file under a root (the shared [`sace_host::WorkspaceDiscovery`]:
//!   symlinks and nested repositories never followed).
//! - [`build_file`] partitions one file ([`crate::parse::partition`]) into a container plus one
//!   symbol per chunk. Chunks are contiguous, so every byte (comments, blank lines, CRLF line
//!   breaks, a BOM, a missing final newline) belongs to exactly one symbol body.
//! - [`project`] is therefore plain concatenation of the live members in
//!   `(order_rank, symbol_id)` order: `project(build_file(text)) == text` byte-for-byte, which
//!   [`round_trip`] checks. The [`SymbolMap`] maps every byte range of the projected file back
//!   to its symbol, with the 1-based line each symbol starts on (`line_offset`).

use crate::LANGUAGE;
use crate::model::{
    TRIVIA_KIND, contract_of, describe, is_hcl_path, is_tfvars_path, members, slug,
};
use crate::parse::partition;
use sace_model::{
    Container, ContainerId, ProjectedContainer, Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for HCL under `root`:
/// Git's view of the work tree inside one, else a plain walk; symlinks and nested
/// repositories skipped.
pub(crate) fn discovery(root: &Path) -> sace_host::WorkspaceDiscovery<'static> {
    sace_host::WorkspaceDiscovery::new(root).select(is_hcl_path)
}

/// Sorted repo-relative paths of every HCL file [`discovery`] lists under `root`.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

/// The bodies import stores for `text`, in order (no bodies for empty text).
pub fn split_bodies(text: &str) -> Vec<&str> {
    partition(text)
        .iter()
        .filter_map(|c| text.get(c.start..c.end))
        .collect()
}

/// Partition `text` (file `rel`) into its container and one symbol per chunk. Refs are left
/// empty (`HclAdapter::relink` fills them against the whole snapshot). Display names repeated
/// in one file (two `locals` blocks, two `provider.aws`) get a `#n` suffix so the scope key
/// `(namespace, display_name)` stays unique; ids are `sym_hcl_<path>__<kind>_<address>`.
pub fn build_file(rel: &str, text: &str, path_slug: &str) -> (Container, Vec<SymbolVersion>) {
    let cid = format!("ctr_hcl_{path_slug}");
    let mut names: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut syms = Vec::new();
    let mut first_line: u32 = 1;
    for (i, body) in split_bodies(text).into_iter().enumerate() {
        let d = describe(body);
        let source_line = first_line.saturating_add(d.line).saturating_sub(1);
        let newlines = u32::try_from(body.matches('\n').count()).unwrap_or(u32::MAX);
        first_line = first_line.saturating_add(newlines);
        let n = names
            .entry((d.namespace.clone(), d.display.clone()))
            .or_insert(0);
        *n += 1;
        let display = if *n == 1 {
            d.display.clone()
        } else {
            format!("{}#{n}", d.display)
        };
        let tail = if d.kind == TRIVIA_KIND {
            TRIVIA_KIND.to_string()
        } else {
            format!("{}_{}", slug(&d.kind), slug(&d.display))
        };
        let base = format!("sym_hcl_{path_slug}__{tail}");
        let mut sid = base.clone();
        let mut k = 2;
        while !taken.insert(sid.clone()) {
            sid = format!("{base}_{k}");
            k += 1;
        }
        let order_rank = u64::try_from(i + 1)
            .unwrap_or(u64::MAX)
            .saturating_mul(1024);
        let mut sv = SymbolVersion {
            symbol_id: sid,
            alive: true,
            language: LANGUAGE.into(),
            kind: d.kind.clone(),
            display_name: display,
            namespace: d.namespace.clone(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "public".into(),
            body: body.to_string(),
            doc: d.doc.clone(),
            contract: contract_of(&d, body),
            refs: BTreeSet::new(),
            order_rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            source_line: Some(source_line),
            last_commit: String::new(),
            sym_ver: 0,
        };
        sv.rehash();
        syms.push(sv);
    }
    let kind = if is_tfvars_path(rel) {
        "tfvars"
    } else {
        "module"
    };
    let mut ctr = Container::new(cid, LANGUAGE, kind, rel, true);
    ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
    ctr.rehash();
    (ctr, syms)
}

/// Byte-range -> symbol source map of one projected file: sorted, contiguous, covering the
/// whole file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SymbolMap {
    pub entries: Vec<SymbolMapEntry>,
}

impl SymbolMap {
    /// The symbol owning byte offset `byte` of the projected file.
    pub fn symbol_at(&self, byte: usize) -> Option<&SymbolId> {
        let i = self.entries.partition_point(|e| e.end_byte <= byte);
        self.entries
            .get(i)
            .filter(|e| e.start_byte <= byte && byte < e.end_byte)
            .and_then(|e| e.symbol_id.as_ref())
    }

    /// The symbol owning the first byte of 1-based `line` of the projected file `text`.
    pub fn symbol_at_line(&self, text: &str, line: u32) -> Option<&SymbolId> {
        let target = usize::try_from(line.checked_sub(1)?).ok()?;
        let start = if target == 0 {
            0
        } else {
            text.bytes()
                .enumerate()
                .filter(|&(_, b)| b == b'\n')
                .nth(target - 1)
                .map(|(i, _)| i + 1)?
        };
        self.symbol_at(start)
    }

    /// Byte range of `symbol_id` in the projected file.
    pub fn range_of(&self, symbol_id: &str) -> Option<(usize, usize)> {
        self.entries
            .iter()
            .find(|e| e.symbol_id.as_deref() == Some(symbol_id))
            .map(|e| (e.start_byte, e.end_byte))
    }
}

/// Concatenate `mems` (already in projection order) into the file text and its map.
pub fn project_members(mems: &[&SymbolVersion]) -> (String, SymbolMap) {
    let mut text = String::new();
    let mut entries = Vec::with_capacity(mems.len());
    let mut line: u32 = 1;
    for sv in mems {
        let start = text.len();
        text.push_str(&sv.body);
        entries.push(SymbolMapEntry {
            start_byte: start,
            end_byte: text.len(),
            symbol_id: Some(sv.symbol_id.clone()),
            line_offset: line,
        });
        let breaks = sv.body.bytes().filter(|&b| b == b'\n').count();
        line = line.saturating_add(u32::try_from(breaks).unwrap_or(u32::MAX));
    }
    (text, SymbolMap { entries })
}

/// Project container `container_id` of `snapshot` (see the module docs).
pub fn project(
    snapshot: &Snapshot,
    container_id: &ContainerId,
) -> Result<ProjectedContainer, String> {
    let ctr = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("container `{container_id}` not found"))?;
    let (text, map) = project_members(&members(snapshot, container_id));
    Ok(ProjectedContainer {
        files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
        maps: BTreeMap::from([(ctr.path_meta.clone(), map.entries)]),
    })
}

/// Check the lossless round trip of `text`: its bodies concatenate back to it byte-for-byte,
/// and each body re-partitions into exactly itself (a re-import yields the same symbols).
pub fn round_trip(text: &str) -> Result<(), String> {
    let bodies = split_bodies(text);
    let joined: String = bodies.concat();
    if joined != text {
        let at = joined
            .bytes()
            .zip(text.bytes())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| joined.len().min(text.len()));
        return Err(format!("projection differs from the source at byte {at}"));
    }
    for (i, body) in bodies.iter().enumerate() {
        let again = split_bodies(body);
        if again.as_slice() != [*body] {
            return Err(format!(
                "body {} of {} does not re-partition into itself ({} chunks)",
                i + 1,
                bodies.len(),
                again.len()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{build_file, discover, project, project_members, round_trip, split_bodies};
    use crate::model::members;
    use sace_model::Snapshot;

    const MAIN_TF: &str = "# Network module.\nterraform {\n  required_version = \">= 1.5\"\n}\n\nprovider \"aws\" {\n  region = var.region\n}\n\nprovider \"aws\" {\n  alias  = \"west\"\n  region = \"us-west-2\"\n}\n\n/* The region. */\nvariable \"region\" {\n  type    = string\n  default = \"eu-west-1\" # inline\n}\n\nlocals {\n  name = \"${var.region}-logs\"\n}\n\nlocals {\n  other = { a = [1, 2] }\n}\n\nresource \"aws_s3_bucket\" \"logs\" {\n  bucket = local.name\n} # end\n# trailing comment\n";

    fn snap_of(rel: &str, text: &str) -> (Snapshot, String) {
        let (ctr, syms) = build_file(rel, text, "main_tf");
        let mut snap = Snapshot::default();
        let cid = ctr.container_id.clone();
        snap.containers.insert(cid.clone(), ctr);
        for sv in syms {
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        (snap, cid)
    }

    #[test]
    fn projection_is_byte_exact() {
        let (snap, cid) = snap_of("main.tf", MAIN_TF);
        let out = project(&snap, &cid).unwrap();
        assert_eq!(out.files.get("main.tf").map(String::as_str), Some(MAIN_TF));
        round_trip(MAIN_TF).unwrap();
    }

    #[test]
    fn build_file_names_and_dedups() {
        let (snap, _) = snap_of("main.tf", MAIN_TF);
        let mut names: Vec<(String, String, String)> = snap
            .symbols
            .values()
            .map(|s| (s.symbol_id.clone(), s.kind.clone(), s.display_name.clone()))
            .collect();
        names.sort();
        let displays: Vec<&str> = names.iter().map(|n| n.2.as_str()).collect();
        for want in [
            "terraform",
            "provider.aws",
            "provider.aws.west",
            "var.region",
            "locals",
            "locals#2",
            "aws_s3_bucket.logs",
            "trivia",
        ] {
            assert!(displays.contains(&want), "{want} missing in {displays:?}");
        }
        let logs = snap
            .symbols
            .values()
            .find(|s| s.display_name == "aws_s3_bucket.logs")
            .unwrap();
        assert_eq!(
            logs.symbol_id,
            "sym_hcl_main_tf__resource_aws_s3_bucket_logs"
        );
        assert!(logs.body.ends_with("} # end\n"));
        let var = snap
            .symbols
            .values()
            .find(|s| s.display_name == "var.region")
            .unwrap();
        assert!(var.body.starts_with("\n/* The region. */\nvariable"));
        let trivia = snap.symbols.values().find(|s| s.kind == "trivia").unwrap();
        assert_eq!(trivia.body, "# trailing comment\n");
        let ids: std::collections::BTreeSet<&str> =
            snap.symbols.keys().map(String::as_str).collect();
        assert_eq!(ids.len(), snap.symbols.len());
    }

    #[test]
    fn round_trip_edge_cases() {
        for text in [
            "",
            "\n",
            "# only a comment",
            "\u{feff}variable \"x\" {}\n",
            "a = 1",
            "a = 1\r\nb = [\r\n  1,\r\n  2,\r\n]\r\n",
            "block {\n  nested {\n    k = \"}\"\n  }\n}\n\n\n# tail\n\n",
            "s = \"unterminated\nnext = 1\n",
            "c = 1 /* multi\nline */\nd = 2\n",
            "e = \"${ { a = \"}\" } }\"\n",
            "resource \"a\" \"b\" {\n",
            "}}}\n{{{\n",
            "k = \"\\\"${x}\\\"\" // c\n",
            "\u{540d}\u{524d} = \"\u{5024}\"\n",
            "v = <<EOF\n}\nEOF\nw = 2\n",
        ] {
            let joined: String = split_bodies(text).concat();
            assert_eq!(joined, text, "lossless concat of {text:?}");
        }
        round_trip("a = 1\nb = { c = 2 }\n# t\n").unwrap();
    }

    #[test]
    fn concat_is_lossless_on_byte_soup() {
        let alphabet = [
            "{", "}", "[", "]", "(", ")", "\"", "${", "%{", "<<EOF\n", "EOF", "\n", "\r\n", " ",
            "=", "#", "//", "/*", "*/", "a", "var.x", ".", "\\", "1", "\u{e9}",
        ];
        let mut seed: u64 = 0x5eed;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap_or_default()
        };
        for _ in 0..2000 {
            let len = next() % 40;
            let text: String = (0..len)
                .map(|_| alphabet[next() % alphabet.len()])
                .collect();
            let (snap, cid) = snap_of("x.tf", &text);
            let out = project(&snap, &cid).unwrap();
            assert_eq!(out.files.get("x.tf"), Some(&text), "{text:?}");
        }
    }

    #[test]
    fn symbol_map_is_contiguous_and_tracks_lines() {
        let (snap, cid) = snap_of("main.tf", MAIN_TF);
        let mems = members(&snap, &cid);
        let (text, map) = project_members(&mems);
        let mut at = 0;
        for e in &map.entries {
            assert_eq!(e.start_byte, at);
            at = e.end_byte;
        }
        assert_eq!(at, text.len());
        let logs = "sym_hcl_main_tf__resource_aws_s3_bucket_logs";
        let (s, e) = map.range_of(logs).unwrap();
        assert!(text[s..e].contains("resource \"aws_s3_bucket\" \"logs\""));
        assert_eq!(map.symbol_at(s).map(String::as_str), Some(logs));
        let entry = map
            .entries
            .iter()
            .find(|m| m.symbol_id.as_deref() == Some(logs))
            .unwrap();
        let line = u32::try_from(text[..s].matches('\n').count() + 1).unwrap();
        assert_eq!(entry.line_offset, line);
        assert_eq!(
            map.symbol_at_line(&text, line).map(String::as_str),
            Some(logs)
        );
        assert_eq!(map.symbol_at(text.len()), None);
        assert_eq!(map.symbol_at_line(&text, 0), None);
    }

    #[test]
    fn discover_skips_tool_dirs() {
        let dir = std::env::temp_dir().join(format!("sace-hcl-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("env/.terraform/modules")).unwrap();
        std::fs::write(dir.join("env/main.tf"), "variable \"a\" {}\n").unwrap();
        std::fs::write(dir.join("env/prod.tfvars"), "a = 1\n").unwrap();
        std::fs::write(dir.join("env/.terraform/modules/m.tf"), "x = 1\n").unwrap();
        std::fs::write(dir.join("README.md"), "# no\n").unwrap();
        let found = discover(&dir).unwrap();
        assert_eq!(
            found,
            vec!["env/main.tf".to_string(), "env/prod.tfvars".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
