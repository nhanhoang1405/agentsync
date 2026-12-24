//! Line-based merging of files that several devices append to.

use std::collections::HashSet;

use serde_json::Value;

fn lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    content
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
}

/// Combine two copies of the prompt history, ordered by time. When one copy
/// already holds every line of the other, that copy is returned unchanged.
pub fn prompts(local: &[u8], remote: &[u8]) -> Vec<u8> {
    let in_local: HashSet<_> = lines(local).collect();
    let in_remote: HashSet<_> = lines(remote).collect();
    if in_local.is_subset(&in_remote) {
        return remote.to_vec();
    }
    if in_remote.is_subset(&in_local) {
        return local.to_vec();
    }
    let mut entries = timed(lines(remote));
    entries.extend(
        timed(lines(local))
            .into_iter()
            .filter(|(_, line)| !in_remote.contains(line)),
    );
    entries.sort_by_key(|(time, _)| *time);
    let mut merged = Vec::with_capacity(local.len() + remote.len());
    for (_, line) in entries {
        merged.extend_from_slice(line);
        merged.push(b'\n');
    }
    merged
}

/// Pair each line with its timestamp; a line without one follows its predecessor.
fn timed<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Vec<(i64, &'a [u8])> {
    let mut latest = 0;
    lines
        .map(|line| {
            if let Some(time) = serde_json::from_slice::<Value>(line)
                .ok()
                .and_then(|entry| entry.get("timestamp")?.as_i64())
            {
                latest = time;
            }
            (latest, line)
        })
        .collect()
}

/// Whether `loser` holds a line that `winner` does not.
pub fn loses_lines(loser: &[u8], winner: &[u8]) -> bool {
    let kept: HashSet<_> = lines(winner).collect();
    lines(loser).any(|line| !kept.contains(line))
}

/// Combine two changed copies of an index with one entry per line. `base` is
/// the copy both started from: entries missing from one side were deleted there.
/// Without it, every entry is kept.
pub fn index(base: Option<&[u8]>, local: &[u8], remote: &[u8]) -> Vec<u8> {
    fn split(text: &[u8]) -> Vec<&[u8]> {
        if text.is_empty() {
            return Vec::new();
        }
        text.strip_suffix(b"\n")
            .unwrap_or(text)
            .split(|byte| *byte == b'\n')
            .collect()
    }
    let (mine, theirs) = (split(local), split(remote));
    let shared: HashSet<_> = base.into_iter().flat_map(lines).collect();
    let in_local: HashSet<_> = mine.iter().copied().collect();
    let mut merged: Vec<_> = theirs
        .iter()
        .copied()
        .filter(|line| in_local.contains(line) || !shared.contains(line))
        .collect();
    // Put each new local entry behind the entry it follows locally.
    let mut position = 0;
    for line in mine.iter().copied().filter(|line| !line.is_empty()) {
        if let Some(found) = merged.iter().position(|other| *other == line) {
            position = found + 1;
        } else if !shared.contains(line) {
            merged.insert(position, line);
            position += 1;
        }
    }
    // Keep the exact bytes of a copy that already is the result.
    if merged == theirs {
        remote.to_vec()
    } else if merged == mine {
        local.to_vec()
    } else {
        let mut content = merged.join(&b'\n');
        content.push(b'\n');
        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(time: i64, text: &str) -> String {
        format!("{{\"display\":\"{text}\",\"timestamp\":{time}}}\n")
    }

    #[test]
    fn prompts_from_two_devices_are_all_kept_in_order() {
        let shared = prompt(1, "shared");
        let local = format!("{shared}{}{}", prompt(3, "local"), prompt(5, "late"));
        let remote = format!("{shared}{}", prompt(4, "remote"));
        let merged = prompts(local.as_bytes(), remote.as_bytes());
        let expected = format!(
            "{shared}{}{}{}",
            prompt(3, "local"),
            prompt(4, "remote"),
            prompt(5, "late")
        );
        assert_eq!(String::from_utf8(merged.clone()).unwrap(), expected);
        // Both devices settle on the same bytes afterwards.
        assert_eq!(prompts(local.as_bytes(), &merged), merged);
        assert_eq!(prompts(&merged, remote.as_bytes()), merged);
    }

    fn merged(base: Option<&str>, local: &str, remote: &str) -> String {
        let merged = index(base.map(str::as_bytes), local.as_bytes(), remote.as_bytes());
        String::from_utf8(merged).unwrap()
    }

    #[test]
    fn index_changes_of_both_devices_are_combined() {
        let base = "# Memory\n\n- a\n- b\n- c\n";
        // One device added d and deleted a; the other added e and changed c.
        let local = "# Memory\n\n- b\n- d\n- c\n";
        let remote = "# Memory\n\n- a\n- b\n- c2\n- e\n";
        let result = "# Memory\n\n- b\n- d\n- c2\n- e\n";
        assert_eq!(merged(Some(base), local, remote), result);
        // The other device then takes the result as it is.
        assert_eq!(merged(Some(remote), remote, result), result);
    }

    #[test]
    fn an_index_without_a_shared_copy_keeps_every_entry() {
        assert_eq!(
            merged(None, "# Memory\n- a\n- c\n", "# Memory\n- b\n- c\n"),
            "# Memory\n- a\n- b\n- c\n"
        );
        // A copy that already holds everything keeps its bytes.
        assert_eq!(merged(None, "- a", ""), "- a");
        assert_eq!(merged(None, "", "- a\n"), "- a\n");
        assert_eq!(merged(None, "- a\n- b", "- b\n"), "- a\n- b");
        assert_eq!(merged(None, "- b\n", "- a\n- b"), "- a\n- b");
    }

    #[test]
    fn a_transcript_is_worth_keeping_only_with_lines_of_its_own() {
        assert!(!loses_lines(b"1\n2\n", b"1\n2\n3\n"));
        assert!(!loses_lines(b"2\n1", b"1\n2\n"));
        assert!(loses_lines(b"1\nx\n", b"1\n2\n3\n"));
    }

    #[test]
    fn a_copy_that_holds_everything_is_not_rewritten() {
        let short = prompt(1, "one");
        // Out of order on purpose: an existing file keeps its own order.
        let long = format!("{}{short}", prompt(2, "two"));
        assert_eq!(prompts(long.as_bytes(), short.as_bytes()), long.as_bytes());
        assert_eq!(prompts(short.as_bytes(), long.as_bytes()), long.as_bytes());
        assert_eq!(prompts(b"", long.as_bytes()), long.as_bytes());
    }

    #[test]
    fn lines_without_a_time_stay_behind_their_predecessor() {
        let local = format!("{}not json\n{}", prompt(1, "a"), prompt(9, "z"));
        let remote = prompt(5, "m");
        assert_eq!(
            String::from_utf8(prompts(local.as_bytes(), remote.as_bytes())).unwrap(),
            format!(
                "{}not json\n{}{}",
                prompt(1, "a"),
                prompt(5, "m"),
                prompt(9, "z")
            )
        );
    }
}
