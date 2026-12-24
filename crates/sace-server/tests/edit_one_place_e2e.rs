//! `edit` by path, through `/v1/repos/{repo}/sgp`, in a file that shows its symbols further to the
//! right than they are stored: text copied from one function must not change another.

#![allow(clippy::expect_used, reason = "integration test helper")]

#[path = "edit_one_place/random.rs"]
mod random;

#[path = "edit_one_place/server.rs"]
mod server;

use serde_json::{Value, json};
use server::Server;

const APP: &str = "\
namespace app
  function a(n)
    if n > 0
      let x = n + 1
      let y = x + 2
      return y
    end
    return n
  end

  function b(n)
    let x = n + 1
    let y = x + 2
    return y
  end
end
";

fn in_file(old: &str, new: &str) -> Value {
    json!({ "op": "edit", "path": "app.sal", "old": old, "new": new })
}

const LINES: &str = "    let x = n + 1\n    let y = x + 2\n";
const EDITED: &str = "    let x = n + 1\n    let y = x + 9\n";

/// `LINES` is in the file once, in `b`, and in the stored text of `a`.
#[tokio::test]
async fn lines_copied_from_one_function_do_not_change_another() {
    let server = Server::boot(APP);
    assert_eq!(APP.matches(LINES).count(), 1);
    let refused = server
        .edit(in_file(LINES, EDITED))
        .await
        .expect_err("`a` or `b`");
    for part in [
        "app.sal:4, in `a`",
        "      let x = n + 1\\n      let y = x + 2",
        "app.sal:12, in `b`",
        "    let x = n + 1\\n    let y = x + 2",
    ] {
        assert!(refused.contains(part), "`{part}` in {refused}");
    }
}

#[tokio::test]
async fn an_edit_with_one_place_is_made_there() {
    let server = Server::boot(APP);
    let in_a = APP.replacen("      let y = x + 2", "      let y = x + 9", 1);
    let in_b = APP.replace(LINES, EDITED);
    let named = |target: &str, old: &str, new: &str| {
        json!({
            "op": "edit",
            "target": target,
            "old": old,
            "new": new,
        })
    };
    let first = |text: &str| format!("  function b(n)\n{text}");
    let view_branch = (
        "    if n > 0\n      let x = n + 1\n      let y = x + 2\n",
        "    if n > 0\n      let x = n + 1\n      let y = x + 9\n",
    );
    let stored_leaf = ("n + 1\n  let y = x + 2", "n + 1\n  let y = x + 9");
    let stored_branch = (
        format!("  if n > 0\n{LINES}"),
        format!("  if n > 0\n{EDITED}"),
    );
    for (step, wanted) in [
        // Whole-file edits match text as shown in the file view.
        (in_file(&first(LINES), &first(EDITED)), &in_b),
        (in_file(view_branch.0, view_branch.1), &in_a),
        // Named-symbol edits match either the symbol's stored text or its file view.
        (named("app.sal::b", stored_leaf.0, stored_leaf.1), &in_b),
        (
            named("app.sal::a", &stored_branch.0, &stored_branch.1),
            &in_a,
        ),
        (named("app.sal::a", LINES, EDITED), &in_a),
        (named("app.sal::b", LINES, EDITED), &in_b),
    ] {
        let shown = step.to_string();
        assert_eq!(server.edit(step).await.as_ref(), Ok(wanted), "{shown}");
    }
    // Whole-file edits whose `old` only appears in stored text (absent from the file view)
    // are refused rather than silently matching another indentation.
    for step in [
        in_file(stored_leaf.0, stored_leaf.1),
        in_file(&stored_branch.0, &stored_branch.1),
    ] {
        let shown = step.to_string();
        let refused = server.edit(step).await.expect_err(&shown);
        assert!(
            refused.contains("not in the file view"),
            "{shown}: {refused}"
        );
    }
}

/// `    return` is stored in `a` at one place and shown in the file at two others.
#[tokio::test]
async fn a_named_symbol_can_have_two_places_as_well() {
    let server = Server::boot(APP);
    let refused = server
        .edit(json!({
            "op": "edit", "target": "app.sal::a", "old": "    return", "new": "    give",
        }))
        .await
        .expect_err("two returns");
    assert!(
        refused.contains("app.sal:6") && refused.contains("app.sal:8"),
        "{refused}"
    );
}

/// Two lines of `narrow`, which the file view has once, fit three equal lines of `wide` twice:
/// at the first and, overlapping that, at the second.
#[tokio::test]
async fn overlapping_matches_are_more_than_one() {
    const LOG: &str = "\
namespace app
  function wide(out, n)
    if n > 0
      push(out, 0)
      push(out, 0)
      push(out, 0)
    end
  end

  function narrow(out)
    push(out, 0)
    push(out, 0)
  end
end
";
    let old = "    push(out, 0)\n    push(out, 0)\n";
    let new = "    push(out, 0)\n    push(out, 1)\n";
    assert_eq!(LOG.matches(old).count(), 1);
    let server = Server::boot(LOG);
    let refused = server.edit(in_file(old, new)).await;
    let refused = refused.expect_err("`wide` twice, or `narrow`");
    for part in [
        "app.sal:4, in `wide`",
        "app.sal:5, in `wide`",
        "app.sal:11, in `narrow`",
    ] {
        assert!(refused.contains(part), "`{part}` in {refused}");
    }
    let named = json!({ "op": "edit", "target": "app.sal::narrow", "old": old, "new": new });
    assert_eq!(server.edit(named).await, Ok(LOG.replace(old, new)));
}
