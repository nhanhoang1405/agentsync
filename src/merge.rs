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
