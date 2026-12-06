use leta_types::{
    ChangePreview, FilePreview, PreviewHunk, PreviewLine, PreviewLineKind,
};
use similar::{ChangeTag, TextDiff};

const CONTEXT_LINES: usize = 3;

/// Build a line-level preview from the old and new contents of one file.
pub fn build_diff_preview(
    path: impl Into<String>,
    old: &str,
    new: &str,
) -> Option<FilePreview> {
    let path = path.into();
    let diff = TextDiff::from_lines(old, new);
    let mut hunks = Vec::new();

    for group in diff.grouped_ops(CONTEXT_LINES) {
        let mut lines = Vec::new();
        let mut old_start = None;
        let mut old_end = 0usize;
        let mut new_start = None;
        let mut new_end = 0usize;

        for op in &group {
            let old_range = op.old_range();
            let new_range = op.new_range();

            if old_start.is_none() {
                old_start = Some(old_range.start);
            }
            if new_start.is_none() {
                new_start = Some(new_range.start);
            }
            old_end = old_range.end;
            new_end = new_range.end;

            for change in diff.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Delete => PreviewLineKind::Remove,
                    ChangeTag::Insert => PreviewLineKind::Add,
                    ChangeTag::Equal => PreviewLineKind::Context,
                };
                lines.push(PreviewLine {
                    kind,
                    old_line: change.old_index().map(|index| index as u32 + 1),
                    new_line: change.new_index().map(|index| index as u32 + 1),
                    text: change
                        .value()
                        .trim_end_matches(&['\r', '\n'][..])
                        .to_string(),
                });
            }
        }

        if lines.is_empty() {
            continue;
        }

        let old_start = old_start.unwrap_or(0);
        let new_start = new_start.unwrap_or(0);
        hunks.push(PreviewHunk {
            old_start: old_start as u32 + 1,
            old_lines: old_end.saturating_sub(old_start) as u32,
            new_start: new_start as u32 + 1,
            new_lines: new_end.saturating_sub(new_start) as u32,
            lines,
        });
    }

    if hunks.is_empty() {
        None
    } else {
        Some(FilePreview { path, hunks })
    }
}

/// Build a preview for a newly created file: every line is an addition.
pub fn build_added_preview(path: impl Into<String>, new: &str) -> Option<FilePreview> {
    let lines: Vec<&str> = new.lines().collect();
    if lines.is_empty() {
        return None;
    }

    Some(FilePreview {
        path: path.into(),
        hunks: vec![PreviewHunk {
            old_start: 1,
            old_lines: 0,
            new_start: 1,
            new_lines: lines.len() as u32,
            lines: lines
                .into_iter()
                .enumerate()
                .map(|(index, text)| PreviewLine {
                    kind: PreviewLineKind::Add,
                    old_line: None,
                    new_line: Some(index as u32 + 1),
                    text: text.to_string(),
                })
                .collect(),
        }],
    })
}

pub fn change_preview(files: Vec<FilePreview>, notes: Vec<String>) -> Option<ChangePreview> {
    if files.is_empty() && notes.is_empty() {
        None
    } else {
        Some(ChangePreview { files, notes })
    }
}
