//! Three-way merge mechanics and the "unchanged clean regions" matcher (ADR 017 §2, §4.5).
//!
//! Merges run `git merge-file` in an isolated temp directory (Git never sees live paths). The
//! internal evidence output uses a marker size `N` chosen so that no input line can be mistaken
//! for a marker; it is parsed into clean segments and conflict hunks, which become the pattern a
//! resolved live file must match: every clean segment unchanged, anything inside a hunk.

use std::fs;
use std::process::Command;

pub(crate) const CUSTOMIZATIONS_HEADING: &str = "## Repository Customizations";

const MIN_MARKER: usize = 32;
const MAX_MARKER: usize = 1024;

pub(crate) fn split_lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split_inclusive(|&b| b == b'\n').collect()
}

/// Smallest marker size in 32, 64, …, 1024 that no input line could collide with.
pub(crate) fn choose_marker_size(inputs: &[&[u8]]) -> Option<usize> {
    let mut n = MIN_MARKER;
    while n <= MAX_MARKER {
        let collides = inputs.iter().any(|input| {
            split_lines(input).iter().any(|line| {
                b"<=>|"
                    .iter()
                    .any(|&c| line.len() >= n && line[..n].iter().all(|&b| b == c))
            })
        });
        if !collides {
            return Some(n);
        }
        n *= 2;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    /// Plain `<<< === >>>` markers (the evidence and `.conflict` outputs).
    Merge,
    /// Includes the `|||` base section (the `.diff3` context view).
    Diff3,
}

/// Raw `git merge-file -p` result: the exit code (number of conflicts, capped at 127) and stdout.
pub(crate) struct RawMerge {
    pub conflicts: i32,
    pub output: Vec<u8>,
}

/// Runs `git merge-file -p` on copies of the inputs. `base = None` is a two-way merge against an
/// empty base. Spawn failures, signals and exit codes outside `0..=127` are errors.
pub(crate) fn git_merge_file(
    local: &[u8],
    base: Option<&[u8]>,
    incoming: &[u8],
    marker_size: usize,
    style: Style,
) -> Result<RawMerge, String> {
    let dir = tempfile::TempDir::new().map_err(|e| format!("temp dir: {e}"))?;
    let write = |name: &str, bytes: &[u8]| {
        fs::write(dir.path().join(name), bytes).map_err(|e| format!("write {name}: {e}"))
    };
    write("local", local)?;
    write("base", base.unwrap_or(b""))?;
    write("incoming", incoming)?;
    let base_label = if base.is_some() { "pristine" } else { "empty" };
    let mut cmd = Command::new("git");
    cmd.env_remove("AB_INTERACTIVE_TOKEN");
    cmd.current_dir(dir.path())
        // Pin the conflict style: `merge-file` otherwise honours `merge.conflictStyle`.
        .args(["-c", "merge.conflictStyle=merge", "merge-file", "-p"])
        .arg(format!("--marker-size={marker_size}"));
    if style == Style::Diff3 {
        cmd.arg("--diff3");
    }
    cmd.args(["-L", "live", "-L", base_label, "-L", "incoming"])
        .args(["local", "base", "incoming"])
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git merge-file: {e}"))?;
    match out.status.code() {
        Some(code) if (0..=127).contains(&code) => Ok(RawMerge {
            conflicts: code,
            output: out.stdout,
        }),
        Some(code) => Err(format!(
            "git merge-file failed (exit {code}): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        None => Err("git merge-file was terminated by a signal".to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Segment {
    /// Clean lines with the 1-based line number (in merge-output numbering) of the first one.
    Clean {
        first_line: usize,
        lines: Vec<Vec<u8>>,
    },
    Hunk,
}

/// Parses a plain-style merge output at `marker_size` into alternating segments
/// `C0 H1 C1 … Hk Ck` (clean segments may be empty). Fails on malformed markers or when
/// `expected_hunks` (if given) does not match.
pub(crate) fn parse_merged(
    output: &[u8],
    marker_size: usize,
    expected_hunks: Option<i32>,
) -> Result<Vec<Segment>, String> {
    let open = [vec![b'<'; marker_size], b" live\n".to_vec()].concat();
    let mid = [vec![b'='; marker_size], b"\n".to_vec()].concat();
    let close = [vec![b'>'; marker_size], b" incoming\n".to_vec()].concat();

    let mut segs = vec![Segment::Clean {
        first_line: 1,
        lines: Vec::new(),
    }];
    #[derive(PartialEq)]
    enum State {
        Clean,
        Ours,
        Theirs,
    }
    let mut state = State::Clean;
    let mut hunks = 0i32;
    for (idx, line) in split_lines(output).into_iter().enumerate() {
        let lineno = idx + 1;
        match state {
            State::Clean => {
                if line == open.as_slice() {
                    segs.push(Segment::Hunk);
                    hunks += 1;
                    state = State::Ours;
                } else if line == mid.as_slice() || line == close.as_slice() {
                    return Err(format!("unexpected conflict marker at line {lineno}"));
                } else {
                    match segs.last_mut() {
                        Some(Segment::Clean { lines, .. }) => lines.push(line.to_vec()),
                        _ => segs.push(Segment::Clean {
                            first_line: lineno,
                            lines: vec![line.to_vec()],
                        }),
                    }
                }
            }
            State::Ours => {
                if line == mid.as_slice() {
                    state = State::Theirs;
                } else if line == open.as_slice() || line == close.as_slice() {
                    return Err(format!("malformed conflict hunk at line {lineno}"));
                }
            }
            State::Theirs => {
                if line == close.as_slice() {
                    state = State::Clean;
                    segs.push(Segment::Clean {
                        first_line: lineno + 1,
                        lines: Vec::new(),
                    });
                } else if line == open.as_slice() || line == mid.as_slice() {
                    return Err(format!("malformed conflict hunk at line {lineno}"));
                }
            }
        }
    }
    if state != State::Clean {
        return Err("unterminated conflict hunk".to_string());
    }
    if let Some(expected) = expected_hunks {
        let ok = if expected < 127 {
            hunks == expected
        } else {
            hunks >= 127
        };
        if !ok {
            return Err(format!(
                "git merge-file reported {expected} conflict(s) but {hunks} hunk(s) were parsed"
            ));
        }
    }
    // Normalize: every clean segment directly follows a hunk or the start; drop the leading
    // placeholder when the output starts with a clean line (already merged above).
    Ok(segs)
}

/// One line of a clean-region pattern; `tolerant` lines compare ignoring trailing whitespace/CR.
#[derive(Debug, Clone)]
struct PatLine {
    bytes: Vec<u8>,
    tolerant: bool,
}

#[derive(Debug, Clone)]
struct PatSeg {
    first_line: usize,
    lines: Vec<PatLine>,
}

/// The clean-region pattern derived from a parsed merge: `C0 * C1 * … * Ck`, where `*` matches
/// any lines. With R9, the pattern is cut after the first clean `## Repository Customizations`
/// heading and ends in a trailing wildcard.
#[derive(Debug, Clone)]
pub(crate) struct Pattern {
    segs: Vec<PatSeg>,
    trailing_wild: bool,
}

/// Where a live file departs from the clean-region pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mismatch {
    pub first_line: usize,
    pub last_line: usize,
}

fn trim_trailing_ws(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b' ' | b'\t' | b'\r' | b'\n') {
        end -= 1;
    }
    &line[..end]
}

pub(super) fn is_heading(line: &[u8]) -> bool {
    trim_trailing_ws(line) == CUSTOMIZATIONS_HEADING.as_bytes()
}

impl Pattern {
    pub(crate) fn from_segments(segments: &[Segment]) -> Self {
        // Merge into strictly alternating C (H C)*, with possibly empty cleans.
        let mut segs: Vec<PatSeg> = Vec::new();
        let mut last_was_clean = false;
        for seg in segments {
            match seg {
                Segment::Clean { first_line, lines } => {
                    let lines = lines
                        .iter()
                        .map(|l| PatLine {
                            bytes: l.clone(),
                            tolerant: false,
                        })
                        .collect::<Vec<_>>();
                    if last_was_clean {
                        segs.last_mut().unwrap().lines.extend(lines);
                    } else {
                        segs.push(PatSeg {
                            first_line: *first_line,
                            lines,
                        });
                    }
                    last_was_clean = true;
                }
                Segment::Hunk => {
                    if !last_was_clean {
                        segs.push(PatSeg {
                            first_line: 0,
                            lines: Vec::new(),
                        });
                    }
                    last_was_clean = false;
                }
            }
        }
        if !last_was_clean {
            segs.push(PatSeg {
                first_line: 0,
                lines: Vec::new(),
            });
        }

        // R9: cut after the first clean customization heading.
        let mut trailing_wild = false;
        let cut = segs.iter().enumerate().find_map(|(si, seg)| {
            seg.lines
                .iter()
                .position(|l| is_heading(&l.bytes))
                .map(|li| (si, li))
        });
        if let Some((si, li)) = cut {
            segs.truncate(si + 1);
            let seg = segs.last_mut().unwrap();
            seg.lines.truncate(li + 1);
            seg.lines[li].tolerant = true;
            trailing_wild = true;
        }
        Pattern {
            segs,
            trailing_wild,
        }
    }

    /// `true` when R9's customization exemption is in effect.
    #[cfg(test)]
    pub(crate) fn has_customization_exemption(&self) -> bool {
        self.trailing_wild
    }

    pub(crate) fn matches(&self, live: &[u8]) -> Result<(), Mismatch> {
        let live = split_lines(live);
        let eq = |p: &PatLine, l: &[u8]| {
            if p.tolerant {
                trim_trailing_ws(&p.bytes) == trim_trailing_ws(l)
            } else {
                p.bytes.as_slice() == l
            }
        };
        let seg_eq_at = |seg: &PatSeg, at: usize| {
            at + seg.lines.len() <= live.len()
                && seg
                    .lines
                    .iter()
                    .zip(&live[at..at + seg.lines.len()])
                    .all(|(p, l)| eq(p, l))
        };
        let fail = |seg: &PatSeg| Mismatch {
            first_line: seg.first_line,
            last_line: seg.first_line + seg.lines.len().saturating_sub(1),
        };

        let k = self.segs.len();
        let first = &self.segs[0];
        if k == 1 && !self.trailing_wild {
            return if live.len() == first.lines.len() && seg_eq_at(first, 0) {
                Ok(())
            } else {
                Err(fail(first))
            };
        }
        if !seg_eq_at(first, 0) {
            return Err(fail(first));
        }
        let mut pos = first.lines.len();
        let mut end = live.len();
        let middle_end = if self.trailing_wild {
            k
        } else {
            let last = &self.segs[k - 1];
            if last.lines.len() > end.saturating_sub(pos) {
                return Err(fail(last));
            }
            let at = end - last.lines.len();
            if !seg_eq_at(last, at) {
                return Err(fail(last));
            }
            end = at;
            k - 1
        };
        for seg in &self.segs[1..middle_end] {
            if seg.lines.is_empty() {
                continue;
            }
            let found = (pos..=end.saturating_sub(seg.lines.len()))
                .filter(|&at| at + seg.lines.len() <= end)
                .find(|&at| seg_eq_at(seg, at));
            match found {
                Some(at) => pos = at + seg.lines.len(),
                None => return Err(fail(seg)),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(local: &str, base: &str, incoming: &str) -> (i32, Vec<u8>, usize) {
        let n =
            choose_marker_size(&[local.as_bytes(), base.as_bytes(), incoming.as_bytes()]).unwrap();
        let raw = git_merge_file(
            local.as_bytes(),
            Some(base.as_bytes()),
            incoming.as_bytes(),
            n,
            Style::Merge,
        )
        .unwrap();
        (raw.conflicts, raw.output, n)
    }

    fn pattern(local: &str, base: &str, incoming: &str) -> Pattern {
        let (c, out, n) = merge(local, base, incoming);
        Pattern::from_segments(&parse_merged(&out, n, Some(c)).unwrap())
    }

    const BASE: &str = "a\nb\nc\nd\ne\nf\ng\n";

    #[test]
    fn marker_size_escalates_past_colliding_lines() {
        assert_eq!(choose_marker_size(&[b"x\n"]), Some(32));
        let line32 = format!("{}\n", "=".repeat(32));
        assert_eq!(choose_marker_size(&[line32.as_bytes()]), Some(64));
        let line1024 = format!("{}\n", "<".repeat(1024));
        assert_eq!(choose_marker_size(&[line1024.as_bytes()]), None);
        // A setext underline shorter than 32 never collides.
        assert_eq!(choose_marker_size(&[b"Title\n=====\n"]), Some(32));
    }

    #[test]
    fn parse_counts_hunks_and_rejects_malformed_output() {
        let (c, out, n) = merge("a\nB1\nc\n", "a\nb\nc\n", "a\nB2\nc\n");
        assert_eq!(c, 1);
        let segs = parse_merged(&out, n, Some(c)).unwrap();
        assert_eq!(segs.iter().filter(|s| **s == Segment::Hunk).count(), 1);
        assert!(parse_merged(&out, n, Some(2)).is_err());
        assert!(parse_merged(&out, 64, Some(1)).is_err());
        let truncated = &out[..out.len() - 10];
        assert!(parse_merged(truncated, n, None).is_err());
    }

    #[test]
    fn resolutions_inside_hunks_pass_and_edits_outside_fail() {
        let local = "a\nB-local\nc\nd\ne\nf\ng\n";
        let incoming = "a\nB-up\nc\nd\ne\nf\nG-up\n";
        let pat = pattern(local, BASE, incoming);
        // Resolve the hunk any way, keep the clean regions.
        pat.matches(b"a\nB-resolved\nextra\nc\nd\ne\nf\nG-up\n")
            .unwrap();
        // Deleting the hunk content entirely is fine.
        pat.matches(b"a\nc\nd\ne\nf\nG-up\n").unwrap();
        // Middle, first and last line edits fail and name the clean range.
        let mid = pat.matches(b"a\nB\nc\nD!\ne\nf\nG-up\n").unwrap_err();
        // `d` is line 8 of the merge output (after the 5-line hunk).
        assert!(mid.first_line <= 8 && mid.last_line >= 8, "{mid:?}");
        assert!(pat.matches(b"A\nB\nc\nd\ne\nf\nG-up\n").is_err());
        assert!(pat.matches(b"a\nB\nc\nd\ne\nf\nG\n").is_err());
        // CRLF and final newline changes fail.
        assert!(pat.matches(b"a\nB\nc\r\nd\ne\nf\nG-up\n").is_err());
        assert!(pat.matches(b"a\nB\nc\nd\ne\nf\nG-up").is_err());
    }

    #[test]
    fn duplicate_clean_text_and_suffix_overlap_are_handled() {
        // Clean text repeats; suffix must not overlap the prefix.
        let base = "x\nh\nx\n";
        let local = "x\nL\nx\n";
        let incoming = "x\nI\nx\n";
        let pat = pattern(local, base, incoming);
        pat.matches(b"x\nanything\nx\n").unwrap();
        pat.matches(b"x\nx\n").unwrap();
        // A single `x` would need prefix and suffix to overlap.
        assert!(pat.matches(b"x\n").is_err());
    }

    #[test]
    fn clean_merge_requires_exact_bytes() {
        let pat = pattern("a\nB\nc\nd\ne\nf\ng\n", BASE, "a\nb\nc\nd\ne\nf\nG\n");
        pat.matches(b"a\nB\nc\nd\ne\nf\nG\n").unwrap();
        assert!(pat.matches(b"a\nB\nc\nd\ne\nf\nG\nmore\n").is_err());
    }

    #[test]
    fn r9_customization_heading_exempts_trailing_text_only_from_clean_segments() {
        let base = "a\nb\n## Repository Customizations\n_none_\n";
        let local = "a\nB-local\n## Repository Customizations\n_none_\n";
        let incoming = "a\nB-up\n## Repository Customizations\n_none_\n";
        let pat = pattern(local, base, incoming);
        assert!(pat.has_customization_exemption());
        pat.matches(b"a\nB\n## Repository Customizations\nmy policy\nmore\n")
            .unwrap();
        // Trailing whitespace / CR on the heading is tolerated.
        pat.matches(b"a\nB\n## Repository Customizations  \r\nmine\n")
            .unwrap();
        // Changed heading fails.
        assert!(
            pat.matches(b"a\nB\n## Repo Customizations\nmine\n")
                .is_err()
        );
        // Text before the heading stays strict: moving clean text fails (documented limitation).
        assert!(
            pat.matches(b"B\n## Repository Customizations\na\n")
                .is_err()
        );

        // A heading only inside a hunk gives no exemption.
        let base2 = "a\nb\nc\n";
        let local2 = "a\nL\n## Repository Customizations\nc\n";
        let incoming2 = "a\nI\nc\n";
        let pat2 = pattern(local2, base2, incoming2);
        assert!(!pat2.has_customization_exemption());
        assert!(pat2.matches(b"a\nx\nc\nextra\n").is_err());
    }

    #[test]
    fn two_way_merge_uses_empty_label() {
        let raw = git_merge_file(b"a\nL\nc\n", None, b"a\nI\nc\n", 7, Style::Merge).unwrap();
        assert!(raw.conflicts >= 1);
        let text = String::from_utf8(raw.output).unwrap();
        assert!(text.contains("<<<<<<< live\n"));
        assert!(text.contains(">>>>>>> incoming\n"));
        let raw3 = git_merge_file(b"a\nL\nc\n", None, b"a\nI\nc\n", 7, Style::Diff3).unwrap();
        assert!(
            String::from_utf8(raw3.output)
                .unwrap()
                .contains("||||||| empty")
        );
    }
}
