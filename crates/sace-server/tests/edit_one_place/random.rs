//! Edits of random files that repeat the same few lines, checked against a search of its own.

use super::server::{Server, stored_functions};
use serde_json::json;

const FILES: usize = 40;
const EDITS: usize = 15;

/// An accepted edit changes the one place where the file view has `old`, or (for a named
/// symbol) the one place in the stored text if the view does not have it. Any other edit is
/// refused and changes nothing (which `edit_in` checks), and an edit whose two readings agree
/// is accepted.
#[tokio::test]
async fn random_edits_change_only_the_place_that_was_named() {
    let server = Server::boot(&random_app(&mut Random(1)));
    let mut random = Random(0x5ace);
    let (mut shown, mut stored, mut refused) = (0, 0, 0);
    let mut wrong = Vec::new();
    for file in 0..FILES {
        let app = random_app(&mut random);
        let repo = format!("random-{file}");
        server.import(&repo, &app);
        for _ in 0..EDITS {
            let old = random_old(&mut random, &app);
            let end = old.trim_end().len();
            let new = format!("{}9{}", &old[..end], &old[end..]);
            let functions = stored_functions(&app);
            let name = &functions[random.below(functions.len())].0;
            let name = (random.below(2) == 0).then_some(name.as_str());
            let place = Place::of(&app, name, &old, &new);
            let step = match name {
                None => json!({ "op": "edit", "path": "app.sal", "old": old, "new": new }),
                Some(name) => {
                    let target = format!("app.sal::{name}");
                    json!({ "op": "edit", "target": target, "old": old, "new": new })
                }
            };
            let result = server.edit_in(&repo, step).await;
            let right = match (&result, &place) {
                (Ok(text), Place::Shown { edited, .. } | Place::Stored { edited }) => {
                    text == edited
                }
                (Err(_), Place::Shown { sure, .. }) => !sure,
                (Ok(_), Place::None) | (Err(_), Place::Stored { .. }) => false,
                (Err(_), Place::None) => true,
            };
            match (&result, &place) {
                (Err(_), _) => refused += 1,
                (Ok(_), Place::Shown { .. }) => shown += 1,
                (Ok(_), _) => stored += 1,
            }
            if !right {
                wrong.push(format!(
                    "in {name:?} of\n{app}\n--- old\n{old}\n--- expected {place:?}\n--- result {result:?}"
                ));
            }
        }
    }
    println!("{shown} edits by the file view, {stored} by the stored text, {refused} refused");
    assert!(
        wrong.is_empty(),
        "{} of {} edits are wrong; the first one {}",
        wrong.len(),
        FILES * EDITS,
        wrong[0]
    );
    assert!(
        shown > 60 && stored > 10 && refused > 60,
        "{shown} {stored} {refused}"
    );
}

/// What an edit may do.
#[derive(Debug)]
enum Place {
    /// The file view has `old` once. `sure` if the stored text has it there as well.
    Shown { edited: String, sure: bool },
    /// Only the stored text has it, once (for a named-symbol edit).
    Stored { edited: String },
    /// Nothing or several places.
    None,
}

impl Place {
    /// For an edit of the function `name` of `app`, or of the whole file.
    fn of(app: &str, name: Option<&str>, old: &str, new: &str) -> Self {
        let functions = stored_functions(app);
        let mut in_view = starts(app, old);
        if let Some(name) = name {
            let from = app.find(&format!("  function {name}(")).expect("function");
            let body = &functions.iter().find(|(n, _)| n == name).expect("name").1;
            let to = from + shown(body).trim_end().len();
            in_view.retain(|at| from <= *at && at + old.len() <= to);
        }
        let in_store: Vec<(usize, usize)> = functions
            .iter()
            .enumerate()
            .filter(|(_, (function, _))| name.is_none_or(|name| name == function))
            .flat_map(|(index, (_, body))| starts(body, old).into_iter().map(move |at| (index, at)))
            .collect();
        let by_store = match in_store[..] {
            [(index, at)] => {
                let mut functions = functions;
                functions[index].1.replace_range(at..at + old.len(), new);
                let bodies: Vec<_> = functions.iter().map(|(_, body)| shown(body)).collect();
                Some(format!("namespace app\n{}end\n", bodies.join("\n")))
            }
            _ => None,
        };
        match (&in_view[..], by_store) {
            ([], Some(edited)) if name.is_some() => Self::Stored { edited },
            ([at], by_store) => {
                let edited = [&app[..*at], new, &app[at + old.len()..]].concat();
                let sure = by_store.as_ref() == Some(&edited);
                Self::Shown { edited, sure }
            }
            _ => Self::None,
        }
    }
}

/// Every byte at which `text` goes on with `old`.
fn starts(text: &str, old: &str) -> Vec<usize> {
    let fits = |at: &usize| text.as_bytes()[*at..].starts_with(old.as_bytes());
    (0..text.len()).filter(fits).collect()
}

/// The lines of `body` as the file shows them.
fn shown(body: &str) -> String {
    let line = |line: &str| match line {
        "" => "\n".to_owned(),
        _ => format!("  {line}\n"),
    };
    body.lines().map(line).collect()
}

/// Two or three functions with runs of equal lines, at up to three depths.
fn random_app(random: &mut Random) -> String {
    let functions: Vec<String> = ["a", "b", "c"][..2 + random.below(2)]
        .iter()
        .map(|name| {
            let mut text = format!("  function {name}(n)\n");
            random_block(random, 4, &mut text);
            text + "  end\n"
        })
        .collect();
    format!("namespace app\n{}end\n", functions.join("\n"))
}

fn random_block(random: &mut Random, indent: usize, text: &mut String) {
    let pad = " ".repeat(indent);
    for part in 0..=random.below(3) {
        if part > 0 && random.below(5) == 0 {
            text.push('\n');
        }
        if indent < 8 && random.below(3) == 0 {
            *text += &[&pad, "if n\n"].concat();
            random_block(random, indent + 2, text);
            *text += &[&pad, "end\n"].concat();
        } else {
            let line = ["push(0)", "push(0)", "x = 1"][random.below(3)];
            let run = [1, 2, 3, 4, 5][random.below(5)];
            *text += &[&pad, line, "\n"].concat().repeat(run);
        }
    }
}

/// One to four lines of `app`: as they are, moved to the left or right, or without the start of
/// the first one; with or without the final newline.
fn random_old(random: &mut Random, app: &str) -> String {
    loop {
        let lines: Vec<&str> = app.split_inclusive('\n').collect();
        let from = random.below(lines.len());
        let to = (from + 1 + random.below(4)).min(lines.len());
        let copied = lines[from..to].concat();
        let mut old = match random.below(6) {
            0 => copied
                .replace("\n  ", "\n")
                .trim_start_matches("  ")
                .to_owned(),
            1 => format!("  {}", copied.trim_end().replace('\n', "\n  ")),
            2 => copied[random.below(5).min(copied.len())..].to_owned(),
            _ => copied,
        };
        if random.below(2) == 0 {
            old.truncate(old.trim_end().len());
        }
        if !old.trim().is_empty() {
            return old;
        }
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % limit as u64).expect("below a usize")
    }
}
