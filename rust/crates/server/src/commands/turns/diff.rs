//! A file's change as a unified patch.

const CONTEXT: usize = 3;
/// Texts with more lines than this between their common ends are shown as
/// replaced whole.
const MOST_COMPARED: usize = 2_000;

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Same,
    Removed,
    Added,
}

fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn changes<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<(Change, &'a str)> {
    let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old_rest, new_rest) = (&old[start..], &new[start..]);
    let end = (old_rest.iter().rev().zip(new_rest.iter().rev()))
        .take_while(|(a, b)| a == b)
        .count();
    let old_middle = &old_rest[..old_rest.len() - end];
    let new_middle = &new_rest[..new_rest.len() - end];
    let same = |line: &&'a str| (Change::Same, *line);
    let mut all: Vec<_> = old[..start].iter().map(same).collect();
    let (rows, columns) = (old_middle.len(), new_middle.len());
    if rows.max(columns) > MOST_COMPARED {
        all.extend(old_middle.iter().map(|line| (Change::Removed, *line)));
        all.extend(new_middle.iter().map(|line| (Change::Added, *line)));
    } else {
        // How many lines the rests of both have in common.
        let mut common = vec![vec![0u32; columns + 1]; rows + 1];
        for row in (0..rows).rev() {
            for column in (0..columns).rev() {
                common[row][column] = if old_middle[row] == new_middle[column] {
                    common[row + 1][column + 1] + 1
                } else {
                    common[row + 1][column].max(common[row][column + 1])
                };
            }
        }
        let (mut row, mut column) = (0, 0);
        while row < rows || column < columns {
            if row < rows && column < columns && old_middle[row] == new_middle[column] {
                all.push((Change::Same, old_middle[row]));
                (row, column) = (row + 1, column + 1);
            } else if row < rows
                && (column == columns || common[row + 1][column] >= common[row][column + 1])
            {
                all.push((Change::Removed, old_middle[row]));
                row += 1;
            } else {
                all.push((Change::Added, new_middle[column]));
                column += 1;
            }
        }
    }
    all.extend(old_rest[old_rest.len() - end..].iter().map(same));
    all
}

/// The patch, with only the names of the file above it. None of no change.
pub fn patch(path: &str, old: Option<&str>, new: &str) -> Option<String> {
    let (before, after) = (lines(old.unwrap_or_default()), lines(new));
    let all = changes(&before, &after);
    let mut out = match old {
        Some(_) => format!("--- {path}\n+++ {path}\n"),
        None => format!(
            "diff --git {} {}\nnew file mode 100644\n--- /dev/null\n+++ {path}\n",
            serde_json::json!(format!("a/{path}")),
            serde_json::json!(format!("b/{path}"))
        ),
    };
    let changed: Vec<usize> = (0..all.len())
        .filter(|at| all[*at].0 != Change::Same)
        .collect();
    let mut at = 0;
    while at < changed.len() {
        let mut last = at;
        while last + 1 < changed.len() && changed[last + 1] - changed[last] <= 2 * CONTEXT + 1 {
            last += 1;
        }
        let from = changed[at].saturating_sub(CONTEXT);
        let to = (changed[last] + CONTEXT + 1).min(all.len());
        let count = |range: &[(Change, &str)], not: Change| {
            range.iter().filter(|(change, _)| *change != not).count()
        };
        let (old_start, new_start) = (
            count(&all[..from], Change::Added),
            count(&all[..from], Change::Removed),
        );
        let (old_count, new_count) = (
            count(&all[from..to], Change::Added),
            count(&all[from..to], Change::Removed),
        );
        let first = |start: usize, count: usize| start + usize::from(count > 0);
        out.push_str(&format!(
            "@@ -{},{old_count} +{},{new_count} @@\n",
            first(old_start, old_count),
            first(new_start, new_count)
        ));
        for (change, line) in &all[from..to] {
            out.push(match change {
                Change::Same => ' ',
                Change::Removed => '-',
                Change::Added => '+',
            });
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
        at = last + 1;
    }
    (!changed.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn writes_the_patches_the_original_writes() {
        let cases: serde_json::Value =
            serde_json::from_str(contract::TURN_CASES_JSON).expect("json");
        let cases = cases["patches"].as_array().expect("cases");
        assert!(cases.len() > 5);
        for case in cases {
            let text = |name: &str| case[name].as_str().expect("text");
            let patch = super::patch("/a/file", Some(text("before")), text("after"));
            assert_eq!(patch.as_deref(), Some(text("patch")));
        }
    }
}
