//! Myers shortest-edit-script line diff.
//!
//! The algorithm is the classic O((N+M)D) Myers search with a trace for
//! backtracking. It is `no_std`, allocation-bounded by the input, and never
//! panics on arbitrary line lists.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// What happened to one line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Present in both inputs.
    Equal,
    /// Present only in the old input.
    Delete,
    /// Present only in the new input.
    Insert,
}

/// One line of the edit script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// Equal, delete, or insert.
    pub kind: Kind,
    /// The line text, without its newline.
    pub text: String,
}

/// Compute a shortest edit script between two line sequences.
pub fn diff_lines(old: &[&str], new: &[&str]) -> Vec<DiffLine> {
    let n = old.len() as isize;
    let m = new.len() as isize;
    let max = (n + m) as usize;
    // One sentinel slot on each side keeps the `k - 1`/`k + 1` reads valid
    // even when both inputs are empty.
    let offset = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut final_d = 0usize;

    'search: for d in 0..=max {
        trace.push(v.clone());
        let d = d as isize;
        let mut k = -d;
        while k <= d {
            let index = (k + offset) as usize;
            let mut x = if k == -d || (k != d && v[index - 1] < v[index + 1]) {
                v[index + 1]
            } else {
                v[index - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && old[x as usize] == new[y as usize] {
                x += 1;
                y += 1;
            }
            v[index] = x;
            if x >= n && y >= m {
                final_d = d as usize;
                break 'search;
            }
            k += 2;
        }
    }

    let mut script = Vec::new();
    let mut x = n;
    let mut y = m;
    for d in (0..=final_d).rev() {
        let snapshot = &trace[d];
        let d = d as isize;
        let k = x - y;
        let index = (k + offset) as usize;
        let previous_k = if k == -d || (k != d && snapshot[index - 1] < snapshot[index + 1]) {
            k + 1
        } else {
            k - 1
        };
        let previous_index = (previous_k + offset) as usize;
        let previous_x = snapshot[previous_index];
        let previous_y = previous_x - previous_k;
        while x > previous_x && y > previous_y {
            x -= 1;
            y -= 1;
            script.push(DiffLine {
                kind: Kind::Equal,
                text: String::from(new[y as usize]),
            });
        }
        if d > 0 {
            if x == previous_x {
                y -= 1;
                script.push(DiffLine {
                    kind: Kind::Insert,
                    text: String::from(new[y as usize]),
                });
            } else {
                x -= 1;
                script.push(DiffLine {
                    kind: Kind::Delete,
                    text: String::from(old[x as usize]),
                });
            }
        }
    }
    script.reverse();
    script
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use proptest::prop_assert_eq;

    fn script(old: &[&str], new: &[&str]) -> Vec<(Kind, &'static str)> {
        diff_lines(old, new)
            .into_iter()
            .map(|line| (line.kind, unsafe_leak(line.text)))
            .collect()
    }

    /// A test-only identity leak keeps the assertions readable. The crate
    /// itself has no unsafe code; this helper only exists under `cfg(test)`.
    fn unsafe_leak(text: String) -> &'static str {
        alloc::boxed::Box::leak(text.into_boxed_str())
    }

    #[test]
    fn equal_sequences_have_no_edits() {
        assert_eq!(
            script(&["a", "b"], &["a", "b"]),
            vec![(Kind::Equal, "a"), (Kind::Equal, "b")]
        );
    }

    #[test]
    fn insertion_and_deletion_are_minimal() {
        assert_eq!(
            script(&["a", "c"], &["a", "b", "c"]),
            vec![(Kind::Equal, "a"), (Kind::Insert, "b"), (Kind::Equal, "c")]
        );
        assert_eq!(
            script(&["a", "b", "c"], &["a", "c"]),
            vec![(Kind::Equal, "a"), (Kind::Delete, "b"), (Kind::Equal, "c")]
        );
    }

    #[test]
    fn replacement_is_one_delete_and_one_insert() {
        let result = script(&["a", "b"], &["a", "x"]);
        assert_eq!(result.first(), Some(&(Kind::Equal, "a")));
        assert!(result.contains(&(Kind::Delete, "b")));
        assert!(result.contains(&(Kind::Insert, "x")));
    }

    #[test]
    fn empty_inputs_work() {
        assert!(script(&[], &[]).is_empty());
        assert_eq!(script(&[], &["a"]), vec![(Kind::Insert, "a")]);
        assert_eq!(script(&["a"], &[]), vec![(Kind::Delete, "a")]);
    }

    proptest::proptest! {
        #[test]
        fn applying_the_script_reconstructs_both(
            old in proptest::collection::vec("[a-z]{0,4}", 0..16),
            new in proptest::collection::vec("[a-z]{0,4}", 0..16),
        ) {
            let old_refs: Vec<&str> = old.iter().map(String::as_str).collect();
            let new_refs: Vec<&str> = new.iter().map(String::as_str).collect();
            let script = diff_lines(&old_refs, &new_refs);
            let mut rebuilt_old = Vec::new();
            let mut rebuilt_new = Vec::new();
            for line in &script {
                match line.kind {
                    Kind::Equal => {
                        rebuilt_old.push(line.text.clone());
                        rebuilt_new.push(line.text.clone());
                    }
                    Kind::Delete => rebuilt_old.push(line.text.clone()),
                    Kind::Insert => rebuilt_new.push(line.text.clone()),
                }
            }
            prop_assert_eq!(rebuilt_old, old);
            prop_assert_eq!(rebuilt_new, new);
        }
    }
}
