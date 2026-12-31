//! The lines at the end of a commit message such as `Signed-off-by: Name <address>`.
//!
//! What counts as such a block is what git-interpret-trailers(1) says.

/// A line of the block at the end of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Trailer {
        key: String,
        /// With its line breaks if it goes on over several lines.
        value: String,
    },
    /// Anything else.
    Other(String),
}

/// Trailers that Git writes itself. A block with one of them may have other lines, too.
const OWN: [&str; 2] = ["Signed-off-by: ", "(cherry picked from commit "];

/// `Key: value`. Between the key and the colon can be spaces.
fn split(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim_end();
    let is_key = !key.is_empty() && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
    is_key.then_some((key, value.trim_start_matches([' ', '\t'])))
}

/// Where the block begins in `message`, and where it ends.
fn place(message: &str) -> Option<std::ops::Range<usize>> {
    let mut lines = Vec::new();
    let mut at = 0;
    for line in message.split_inclusive('\n') {
        lines.push((at, line));
        at += line.len();
    }
    let is_blank = |line: &str| line.trim().is_empty();
    while lines.last().is_some_and(|(_, line)| is_blank(line)) {
        lines.pop();
    }
    let end = lines.last().map(|(at, line)| at + line.len())?;
    let first = lines.iter().rposition(|(_, line)| is_blank(line))? + 1;
    // (The first paragraph is the subject, whatever it looks like.)
    if lines[..first].iter().all(|(_, line)| is_blank(line)) {
        return None;
    }
    let (mut trailers, mut others, mut has_own, mut goes_on) = (0, 0, false, false);
    for (_, line) in &lines[first..] {
        if line.starts_with([' ', '\t']) {
            // It goes on with the trailer before.
            others += usize::from(!goes_on);
            continue;
        }
        let is_own = OWN.iter().any(|own| line.starts_with(own));
        has_own |= is_own;
        goes_on = is_own || split(line).is_some();
        trailers += usize::from(goes_on);
        others += usize::from(!goes_on);
    }
    let is_block = trailers > 0 && (others == 0 || (has_own && trailers * 3 >= others));
    is_block.then_some(lines[first].0..end)
}

/// The block at the end of `message`, as it is.
pub fn block(message: &str) -> &str {
    place(message).map_or("", |place| &message[place])
}

/// The lines of the block at the end of `message`.
pub fn parse(message: &str) -> Vec<Line> {
    let mut found: Vec<Line> = Vec::new();
    for line in block(message).lines() {
        match (split(line), found.last_mut()) {
            (_, Some(Line::Trailer { value, .. })) if line.starts_with([' ', '\t']) => {
                value.push('\n');
                value.push_str(line);
            }
            (Some((key, value)), _) => found.push(Line::Trailer { key: key.into(), value: value.trim_end().into() }),
            _ => found.push(Line::Other(line.into())),
        }
    }
    found
}

/// `value` in one line.
pub fn unfolded(value: &str) -> String {
    value.lines().map(str::trim).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trailer(key: &str, value: &str) -> Line {
        Line::Trailer { key: key.into(), value: value.into() }
    }

    #[test]
    fn trailers_are_the_last_paragraph() {
        let message = "x\n\nbody\n\nSigned-off-by: A <a@x>\nReviewed-by:B\n and more\n\n";
        assert_eq!(parse(message), [trailer("Signed-off-by", "A <a@x>"), trailer("Reviewed-by", "B\n and more")]);
        assert_eq!(block(message), "Signed-off-by: A <a@x>\nReviewed-by:B\n and more\n");
        assert_eq!(unfolded("B\n and more"), "B and more");
    }

    #[test]
    fn other_lines_need_one_of_gits_trailers() {
        assert_eq!(parse("x\n\nTicket: 12\nnot a trailer\n"), []);
        assert_eq!(
            parse("x\n\nTicket: 12\nnot a trailer\nSigned-off-by: A\n"),
            [trailer("Ticket", "12"), Line::Other("not a trailer".into()), trailer("Signed-off-by", "A")]
        );
        assert_eq!(parse("x\n\n1\n2\n3\n4\nSigned-off-by: A\n"), []);
    }

    #[test]
    fn a_subject_is_no_trailer() {
        for message in ["fix: it\n", "\n\nfix: it\n", "", "\n"] {
            assert_eq!(parse(message), [], "{message:?}");
        }
    }
}
