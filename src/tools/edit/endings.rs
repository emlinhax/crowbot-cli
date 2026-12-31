//! Line endings across an edit, which matches and replaces on LF alone.

use similar::Algorithm;

/// `new`, edited from `old`, with the line endings of `original` (`old` before its CRLFs were
/// folded): each line keeps its own, and an added one takes the file's commoner, LF at a tie.
pub fn restore(original: &str, old: &str, new: &str) -> String {
    let ends: Vec<&str> = original.split('\n').map(end).collect();
    // What follows the last newline has no ending to count.
    let crlf = ends[..ends.len() - 1]
        .iter()
        .filter(|e| **e == CRLF)
        .count();
    let lf = ends.len() - 1 - crlf;
    if crlf == 0 {
        return new.to_owned();
    }
    if lf == 0 {
        return new.replace('\n', CRLF);
    }
    let common = if crlf > lf { CRLF } else { "\n" };
    let (old, new): (Vec<&str>, Vec<&str>) = (old.split('\n').collect(), new.split('\n').collect());
    let mut out = String::with_capacity(original.len());
    for op in similar::capture_diff_slices(Algorithm::Myers, &old, &new) {
        let (from, to) = (op.old_range(), op.new_range());
        for (i, line) in new[to.clone()].iter().enumerate() {
            out.push_str(line);
            // As many lines after as before: changed in place, so each is still that line.
            let own = (from.len() == to.len() && from.start + i + 1 < ends.len())
                .then(|| ends[from.start + i]);
            if to.start + i + 1 < new.len() {
                out.push_str(own.unwrap_or(common));
            }
        }
    }
    out
}

const CRLF: &str = "\r\n";

/// The ending of a line split off at its LF.
fn end(line: &str) -> &'static str {
    if line.ends_with('\r') { CRLF } else { "\n" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(original: &str, new: &str) -> String {
        restore(original, &original.replace(CRLF, "\n"), new)
    }

    #[test]
    fn a_file_of_one_kind_stays_that_kind() {
        assert_eq!(edited("a\nb\n", "a\nx\nb\n"), "a\nx\nb\n");
        assert_eq!(edited("a\r\nb\r\n", "a\nx\nb\n"), "a\r\nx\r\nb\r\n");
        assert_eq!(edited("a", "a\nb\n"), "a\nb\n", "no newline to go by");
    }

    #[test]
    fn in_a_mixed_file_each_line_keeps_its_own_ending() {
        let mixed = "a\r\nb\nc\r\nd";
        assert_eq!(edited(mixed, "a\nB\nc\nd"), "a\r\nB\nc\r\nd");
        assert_eq!(edited(mixed, "b\nc\nd"), "b\nc\r\nd");
        assert_eq!(edited(mixed, "A\nB\nC\nD"), "A\r\nB\nC\r\nD");
    }

    #[test]
    fn an_added_line_takes_the_commoner_ending_and_lf_at_a_tie() {
        assert_eq!(
            edited("a\r\nb\nc\r\n", "a\nb\nx\nc\n"),
            "a\r\nb\nx\r\nc\r\n"
        );
        assert_eq!(edited("a\nb\r\nc\n", "a\nb\nx\nc\n"), "a\nb\r\nx\nc\n");
        assert_eq!(edited("a\r\nb\n", "a\nx\nb\n"), "a\r\nx\nb\n");
        // The last line had no ending of its own to keep.
        assert_eq!(
            edited("a\r\nb\nc\r\nd", "a\nb\nc\nd\n"),
            "a\r\nb\nc\r\nd\r\n"
        );
    }
}
