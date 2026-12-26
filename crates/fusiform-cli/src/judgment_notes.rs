//! What a person should know after setting a grade or a mark, below the reply itself.

use std::collections::BTreeSet;

use serde_json::Value;

use super::{Args, Verb};

/// The efforts from the least to the most. Others follow in alphabetical order.
const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The read that the note needs besides the reply, if any. `--json` prints no note.
pub(super) fn read_for(args: &Args, response: &Value) -> Option<&'static str> {
    if args.json || args.withdraw || response["catalog_withheld"] == true {
        return None;
    }
    match args.verb {
        // Only the ordinary chat grade leaves the efforts alone.
        Verb::Grade if args.kind.is_none() && args.effort_grade.is_none() => {
            Some(fusiform_protocol::TOOL_QUALITY_GRADES)
        }
        // The reply shows a person's own mark in place of the published one.
        Verb::Restore if !args.commit && own_mark(response) => {
            Some(fusiform_protocol::TOOL_QUALITY_MARKS)
        }
        _ => None,
    }
}

/// `history` is the answer to [`read_for`], and `None` if that read failed.
pub(super) fn render(args: &Args, response: &Value, history: Option<&Value>) -> String {
    if args.json || args.withdraw {
        return String::new();
    }
    let model = args.model.as_deref().unwrap_or("<model>");
    match args.verb {
        Verb::Grade if read_for(args, response).is_some() => {
            let Some(history) = history else {
                return format!(
                    "Couldn't check which efforts keep a published grade. To see them: \
                     ck models grades --model {model}\n"
                );
            };
            let efforts = published_efforts(history, args.graded_effort.as_deref());
            let Some(first) = efforts.first() else {
                return String::new();
            };
            format!(
                "Your grade doesn't change these efforts, which keep a published grade of their \
                 own: {}\nTo change one: ck models grade {model} --effort-grade {first} --elo <n> \
                 --eq <n> --reason <text> --commit\n",
                efforts.join(", ")
            )
        }
        Verb::Decommission if args.commit => {
            format!("To take back your own mark: {}\n", take_back(model))
        }
        Verb::Restore if !args.commit => {
            let own = own_mark(response);
            let published = if own {
                history.map(|history| newest_published_mark(&history["marks"]))
            } else {
                Some(response["current"]["decommissioned"] == true)
            };
            match (published, own) {
                (Some(true), _) => String::new(),
                (Some(false), true) => format!(
                    "The catalog hasn't taken this model out of routing. To take back your own \
                     mark: {}\n",
                    take_back(model)
                ),
                (Some(false), false) => {
                    "Nothing to restore: this model isn't taken out of routing.\n".into()
                }
                (None, _) => format!("To take back your own mark: {}\n", take_back(model)),
            }
        }
        _ => String::new(),
    }
}

fn take_back(model: &str) -> String {
    format!("ck models decommission {model} --withdraw --reason <text> --commit")
}

fn own_mark(response: &Value) -> bool {
    response["current"]["marked_by"] == "user"
}

/// Whether the newest published mark takes the model out. The rows come newest first.
fn newest_published_mark(marks: &Value) -> bool {
    let mut rows = marks.as_array().into_iter().flatten();
    rows.find(|row| row["marked_by"] != "user")
        .is_some_and(|row| row["decommissioned"] == true)
}

/// The efforts at which a published grade stays in force next to an ordinary grade that
/// was measured at `measured`. That one is the grade at its own effort.
fn published_efforts<'a>(history: &'a Value, measured: Option<&str>) -> Vec<&'a str> {
    let rows = || history["effort_grades"].as_array().into_iter().flatten();
    // The rows come newest first, so the first one of each side is in force.
    let in_force = |effort: &str, own: bool| {
        rows()
            .find(|row| row["effort_grade"] == effort && (row["graded_by"] == "user") == own)
            .is_some_and(|row| row["withdrawn"] != true)
    };
    let names: BTreeSet<_> = rows()
        .filter_map(|row| row["effort_grade"].as_str())
        .collect();
    let mut efforts: Vec<_> = names
        .into_iter()
        .filter(|effort| Some(*effort) != measured)
        .filter(|effort| in_force(effort, false) && !in_force(effort, true))
        .collect();
    efforts.sort_by_key(|effort| {
        EFFORTS
            .iter()
            .position(|known| known == effort)
            .unwrap_or(EFFORTS.len())
    });
    efforts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn note(command: &[&str], response: Value, history: Option<Value>) -> String {
        let words = ["ck-models"].iter().chain(command);
        let args = crate::parse_args(words.map(std::ffi::OsString::from)).unwrap();
        render(&args, &response, history.as_ref())
    }

    const GRADE: [&str; 8] = [
        "grade", "lab/m", "--elo", "2000", "--eq", "1700", "--reason", "mine",
    ];

    #[test]
    fn a_grade_names_the_efforts_that_keep_a_published_grade() {
        let row = |effort: &str, by: &str, withdrawn: bool| json!({"effort_grade":effort, "graded_by":by, "withdrawn":withdrawn});
        let history = json!({"effort_grades":[
            // A person's grade stands in for the published one until it is withdrawn.
            row("max", "user", true),
            row("max", "user", false),
            row("low", "user", false),
            // The publisher took this one back.
            row("minimal", "operator", true),
            row("minimal", "operator", false),
            row("max", "operator", false),
            row("high", "operator", false),
            row("medium", "operator", false),
            row("low", "operator", false),
        ]});
        for commit in [false, true] {
            let mut command = GRADE.to_vec();
            command.extend(commit.then_some("--commit"));
            let reply = json!({"dry_run":!commit, "current":null});
            let text = note(&command, reply.clone(), Some(history.clone()));
            assert!(text.contains(": medium, high, max\n"), "{text}");
            assert!(
                text.contains("ck models grade lab/m --effort-grade medium --elo"),
                "{text}"
            );

            // A grade measured at an effort is the grade at that effort.
            command.extend(["--effort", "medium"]);
            let text = note(&command, reply.clone(), Some(history.clone()));
            assert!(text.contains(": high, max\n"), "{text}");

            assert_eq!(note(&command, reply.clone(), Some(json!({}))), "");
            let text = note(&command, reply, None);
            assert!(text.contains("ck models grades --model lab/m"), "{text}");
        }
    }

    #[test]
    fn marks_name_the_way_back() {
        let back = "ck models decommission lab/m --withdraw --reason <text> --commit";
        let reason = ["--reason", "mine"];
        let taken_out = |by: &str| json!({"marked_by":by, "decommissioned":true});
        let run = |verb: &str, extra: &[&str], current: Value, history: Option<Value>| {
            let command = [&[verb, "lab/m"][..], &reason, extra].concat();
            note(&command, json!({"current":current}), history)
        };

        let text = run("decommission", &["--commit"], Value::Null, None);
        assert!(text.contains(back), "{text}");
        assert_eq!(run("decommission", &[], Value::Null, None), "");
        let withdrawal = ["--withdraw", "--commit"];
        assert_eq!(
            run("decommission", &withdrawal, taken_out("user"), None),
            ""
        );

        let own = json!({"marks":[taken_out("user")]});
        let text = run("restore", &[], taken_out("user"), Some(own));
        assert!(
            text.starts_with("The catalog hasn't") && text.contains(back),
            "{text}"
        );
        // The publisher marked it and took that back later.
        let lifted = json!({"marks":[
            taken_out("user"), {"marked_by":"operator", "decommissioned":false}, taken_out("operator"),
        ]});
        let text = run("restore", &[], taken_out("user"), Some(lifted));
        assert!(text.contains(back), "{text}");
        let both = json!({"marks":[taken_out("user"), taken_out("operator")]});
        assert_eq!(run("restore", &[], taken_out("user"), Some(both)), "");
        assert_eq!(run("restore", &[], taken_out("operator"), None), "");
        let text = run("restore", &[], Value::Null, None);
        assert!(text.starts_with("Nothing to restore"), "{text}");
        assert_eq!(run("restore", &["--commit"], Value::Null, None), "");
    }
}
