//! Soft-wrapped logical line extraction for Cmd+Click Semantic History.
//!
//! Handles four real-world terminal wrapping modes without requiring window resize:
//! 1. Native terminal soft-wrap (`RowMeta::wrapped() == true`, primary screen & scrollback).
//! 2. Visual edge-to-edge soft-wrap inside `tmux` / `amux` / alt-screen (`\x1b[?7l` + `CUP`),
//!    where `RowMeta::wrapped()` is `false` even though a path or URL spans multiple rows.
//! 3. Multi-pane `tmux` / `amux` vertical splits bounded by box-drawing dividers (`│`, `┃`, `║`),
//!    plus bottom/top status-bar exclusion so pane borders and status lines never bleed into paths.
//! 4. TUI-indented / right-padded wrapped paths & URLs (e.g. Copilot CLI, Claude Code, Ink).

use crate::cell::{Cell, CellFlags, PackedColor};
use crate::screen::{TermModes, TerminalScreen};
use jterm_profile::RemoteArtifact;

/// Maximum number of continuation rows walked above or below the clicked row.
const MAX_WRAP_SPAN_ROWS: usize = 16;

/// Extracted logical-line context around a Cmd+Click cell `(vis_row, col)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickedLineContext {
    /// Reconstructed logical line text (with soft-wrapped continuations stitched cleanly).
    pub text: String,
    /// Exact UTF-8 byte offset inside `text` corresponding to the clicked cell.
    pub byte_offset: usize,
    /// Exact `char` index inside `text` corresponding to the clicked cell.
    pub char_index: usize,
    /// Single-row pane text (within the same `[pane_left, pane_right)` bounds) as a fallback.
    pub single_row_text: String,
    /// Exact UTF-8 byte offset inside `single_row_text` for the clicked cell.
    pub single_row_byte_offset: usize,
    /// Exact `char` index inside `single_row_text` for the clicked cell.
    pub single_row_char_index: usize,
    /// Interned `RemoteHost` string ID for the clicked row (falling back to earlier rows in the wrap).
    pub host_id: u32,
    /// Interned `CurrentDir` string ID for the clicked row (falling back to earlier rows in the wrap).
    pub cwd_id: u32,
    /// Explicit `OSC 8` hyperlink URL on the clicked cell, if any.
    pub osc8_url: Option<String>,
    /// Explicit `OSC 1337;Artifact=` covering the clicked cell, if any.
    pub explicit_artifact: Option<RemoteArtifact>,
}

struct RowSnapshot {
    abs_line: u64,
    cells: Vec<Cell>,
    host_id: u32,
    cwd_id: u32,
    wrapped: bool,
    screen_row: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapJoin {
    None,
    /// Direct cell-for-cell continuation across `[pane_left, pane_right)`.
    Exact,
    /// TUI-padded continuation: slice `prev` up to `prev_end` and resume `next` at `next_start`.
    Padded { prev_end: usize, next_start: usize },
}

#[inline]
fn is_vertical_border_char(ch: char) -> bool {
    matches!(ch, '│' | '┃' | '║' | '┆' | '┇' | '┊' | '┋' | '▏' | '▕')
}

#[inline]
fn is_vertical_border_continuation(ch: char) -> bool {
    is_vertical_border_char(ch)
        || matches!(
            ch,
            '┌' | '┐'
                | '└'
                | '┘'
                | '├'
                | '┤'
                | '┬'
                | '┴'
                | '┼'
                | '┏'
                | '┓'
                | '┗'
                | '┛'
                | '┣'
                | '┫'
                | '┳'
                | '┻'
                | '╋'
                | '╔'
                | '╗'
                | '╚'
                | '╝'
                | '╠'
                | '╣'
                | '╦'
                | '╩'
                | '╬'
                | '╭'
                | '╮'
                | '╰'
                | '╯'
        )
}

#[inline]
fn is_box_or_block_char(ch: char) -> bool {
    let cp = ch as u32;
    (0x2500..=0x259F).contains(&cp)
}

#[inline]
fn is_content_char(ch: char) -> bool {
    ch != '\0' && !ch.is_whitespace() && !is_box_or_block_char(ch)
}

fn is_horizontal_rule(slice: &[Cell]) -> bool {
    let mut non_space = 0usize;
    let mut rule_chars = 0usize;
    for cell in slice {
        if cell.flags.contains(CellFlags::WIDE_SPACER) {
            continue;
        }
        if cell.ch == '\0' || cell.ch.is_whitespace() {
            continue;
        }
        non_space += 1;
        if is_box_or_block_char(cell.ch) {
            rule_chars += 1;
        }
    }
    non_space >= 4 && rule_chars * 10 >= non_space * 8
}

/// Detect a `tmux` / `amux` status bar on row 0 or `rows - 1` of the alternate screen
/// (uniform non-default background or inverse video across the row differing from pane content).
fn looks_like_status_bar(row: &[Cell], neighbor_cell: Cell) -> bool {
    if row.is_empty() {
        return false;
    }
    let sample = row[0];
    let sample_inv = sample.flags.contains(CellFlags::INVERSE);
    let sample_bg = sample.bg;
    if !sample_inv && sample_bg == PackedColor::DEFAULT {
        return false;
    }
    let neighbor_inv = neighbor_cell.flags.contains(CellFlags::INVERSE);
    if sample_inv == neighbor_inv && sample_bg == neighbor_cell.bg {
        return false;
    }
    let matching = row
        .iter()
        .filter(|c| c.bg == sample_bg && c.flags.contains(CellFlags::INVERSE) == sample_inv)
        .count();
    matching * 10 >= row.len() * 8
}

fn trim_trailing_spaces_in_range(cells: &[Cell], left: usize, right: usize) -> usize {
    let mut end = right.min(cells.len());
    while end > left
        && (cells[end - 1].ch == ' ' || cells[end - 1].ch == '\0')
        && !cells[end - 1].flags.contains(CellFlags::WIDE_SPACER)
    {
        end -= 1;
    }
    end
}

fn first_non_space_in_range(cells: &[Cell], left: usize, right: usize) -> usize {
    let end = right.min(cells.len());
    let mut i = left.min(end);
    while i < end {
        let c = cells[i];
        if !c.flags.contains(CellFlags::WIDE_SPACER) && c.ch != ' ' && c.ch != '\0' {
            break;
        }
        i += 1;
    }
    i
}

fn rightmost_content_cell(cells: &[Cell], left: usize, end: usize) -> Option<Cell> {
    if end <= left || end > cells.len() {
        return None;
    }
    let mut idx = end - 1;
    if cells[idx].flags.contains(CellFlags::WIDE_SPACER) && idx > left {
        idx -= 1;
    }
    Some(cells[idx])
}

fn cells_slice_to_plain_string(cells: &[Cell], left: usize, right: usize) -> String {
    let mut out = String::with_capacity(right.saturating_sub(left));
    for c in &cells[left..right.min(cells.len())] {
        if c.flags.contains(CellFlags::WIDE_SPACER) {
            continue;
        }
        out.push(if c.ch == '\0' { ' ' } else { c.ch });
    }
    out
}

fn starts_with_new_item_or_prompt(next_trimmed: &str) -> bool {
    if next_trimmed.is_empty() {
        return true;
    }
    for prefix in [
        "- ", "* ", "+ ", "• ", "▸ ", "▾ ", "❯ ", "$ ", "# ", "% ", "> ",
    ] {
        if next_trimmed.starts_with(prefix) {
            return true;
        }
    }
    if next_trimmed.starts_with('❯') {
        return true;
    }
    // Numbered list item like "1. " or "12) "
    let bytes = next_trimmed.as_bytes();
    let mut digits = 0usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0
        && digits <= 3
        && digits + 1 < bytes.len()
        && matches!(bytes[digits], b'.' | b')')
        && bytes[digits + 1] == b' '
    {
        return true;
    }
    false
}

fn starts_with_os_root_prefix(token: &str) -> bool {
    const ROOTS: &[&str] = &[
        "/Users/",
        "/home/",
        "/tmp/",
        "/var/",
        "/etc/",
        "/opt/",
        "/usr/",
        "/media/",
        "/Volumes/",
        "/Library/",
        "/Applications/",
        "/private/",
        "/System/",
        "/mnt/",
        "/srv/",
        "/root/",
    ];
    ROOTS.iter().any(|r| token.starts_with(r))
}

fn is_pure_path_segment(token: &str) -> bool {
    !token.is_empty()
        && token.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '/' | '.' | '_' | '-' | '+' | '@' | ':' | '~' | '%' | '=' | ','
                )
        })
}

fn classify_wrap_join(
    prev: &RowSnapshot,
    next: &RowSnapshot,
    pane_left: usize,
    pane_right: usize,
    cols: usize,
    rows: usize,
    is_alt: bool,
) -> WrapJoin {
    if pane_right <= pane_left + 1 || prev.cells.len() < pane_right || next.cells.len() < pane_right {
        return WrapJoin::None;
    }

    // Keep pane border columns consistent so horizontal split borders break the logical line.
    if pane_left > 0
        && (!is_vertical_border_char(prev.cells[pane_left - 1].ch)
            || !is_vertical_border_char(next.cells[pane_left - 1].ch))
    {
        return WrapJoin::None;
    }
    if pane_right < cols
        && (!is_vertical_border_char(prev.cells[pane_right].ch)
            || !is_vertical_border_char(next.cells[pane_right].ch))
    {
        return WrapJoin::None;
    }

    if is_horizontal_rule(&prev.cells[pane_left..pane_right])
        || is_horizontal_rule(&next.cells[pane_left..pane_right])
    {
        return WrapJoin::None;
    }

    // Never merge into a top or bottom tmux/amux status bar in alt screen.
    if is_alt {
        if let Some(prev_last) = rightmost_content_cell(&prev.cells, pane_left, pane_right) {
            let next_is_edge = matches!(next.screen_row, Some(0))
                || (rows > 0 && next.screen_row == Some(rows - 1));
            if next_is_edge && looks_like_status_bar(&next.cells, prev_last) {
                return WrapJoin::None;
            }
        }
        if let Some(next_first) = next.cells.get(pane_left).copied() {
            let prev_is_edge = matches!(prev.screen_row, Some(0))
                || (rows > 0 && prev.screen_row == Some(rows - 1));
            if prev_is_edge && looks_like_status_bar(&prev.cells, next_first) {
                return WrapJoin::None;
            }
        }
    }

    // Rule 1A: Explicit terminal soft-wrap flag (primary screen & scrollback).
    if pane_left == 0 && pane_right == cols && prev.wrapped {
        return WrapJoin::Exact;
    }

    // Rule 1B: Visual edge-to-edge soft-wrap (`tmux`/`amux`/`\x1b[?7l` + `CUP`).
    let prev_edge_ok = rightmost_content_cell(&prev.cells, pane_left, pane_right)
        .is_some_and(|c| is_content_char(c.ch));
    let next_edge_ok = is_content_char(next.cells[pane_left].ch);
    if prev_edge_ok && next_edge_ok {
        return WrapJoin::Exact;
    }

    // Rule 2: TUI-padded / indented wrapped paths & URLs (e.g. Copilot CLI, Claude Code, Ink).
    let prev_end = trim_trailing_spaces_in_range(&prev.cells, pane_left, pane_right);
    let next_start = first_non_space_in_range(&next.cells, pane_left, pane_right);
    if prev_end <= pane_left || next_start >= pane_right {
        return WrapJoin::None;
    }

    let pane_width = pane_right - pane_left;
    let trailing_spaces = pane_right - prev_end;
    let next_indent = next_start - pane_left;
    if trailing_spaces > 4 || next_indent > 8 || (prev_end - pane_left) < 16 {
        return WrapJoin::None;
    }

    let Some(prev_last) = rightmost_content_cell(&prev.cells, pane_left, prev_end) else {
        return WrapJoin::None;
    };
    let next_first = next.cells[next_start];
    if !is_content_char(prev_last.ch) || !is_content_char(next_first.ch) {
        return WrapJoin::None;
    }

    let prev_first_col = first_non_space_in_range(&prev.cells, pane_left, prev_end);
    let prev_indent = prev_first_col - pane_left;

    let prev_str = cells_slice_to_plain_string(&prev.cells, prev_first_col, prev_end);
    let next_str = cells_slice_to_plain_string(
        &next.cells,
        next_start,
        trim_trailing_spaces_in_range(&next.cells, next_start, pane_right),
    );
    if starts_with_new_item_or_prompt(&next_str) {
        return WrapJoin::None;
    }

    let prev_tail_token = prev_str.split_whitespace().last().unwrap_or("");
    let next_head_token = next_str.split_whitespace().next().unwrap_or("");
    if prev_tail_token.is_empty() || next_head_token.is_empty() {
        return WrapJoin::None;
    }

    // Do not merge two distinct URLs or distinct root paths listed on consecutive lines.
    if next_head_token.starts_with("http://")
        || next_head_token.starts_with("https://")
        || next_head_token.starts_with("mailto:")
        || next_head_token.starts_with("file://")
        || next_head_token.starts_with("~/")
        || next_head_token.starts_with("./")
        || next_head_token.starts_with("../")
    {
        return WrapJoin::None;
    }
    if prev_tail_token.starts_with('/') && starts_with_os_root_prefix(next_head_token) {
        return WrapJoin::None;
    }

    // A word-wrapping TUI only splits a single token across rows when that token is long
    // enough to fill a substantial fraction of the pane width (never a short prose token).
    let min_broken_len = (pane_width / 2).clamp(16, 24);
    let prev_is_broken_path_or_url = (prev_tail_token.contains('/') || prev_tail_token.contains("://"))
        && prev_tail_token.len() >= min_broken_len;
    let prev_is_middle_wrap_segment = prev_tail_token.len() == prev_str.len()
        && prev_tail_token.len() >= min_broken_len
        && is_pure_path_segment(prev_tail_token)
        && prev_indent == next_indent;
    if !prev_is_broken_path_or_url && !prev_is_middle_wrap_segment {
        return WrapJoin::None;
    }

    // Continuation indent must align with either the previous line's indent or the path's start column
    // (e.g. `  - /home/...` wrapped with 4-space continuation indent).
    let prev_tail_char_offset = prev_str
        .len()
        .saturating_sub(prev_tail_token.len());
    let prev_tail_col_in_pane = prev_indent + prev_str[..prev_tail_char_offset].chars().count();
    let indent_aligned = next_indent <= prev_indent + 4 || next_indent == prev_tail_col_in_pane;
    if !indent_aligned {
        return WrapJoin::None;
    }

    WrapJoin::Padded {
        prev_end,
        next_start,
    }
}

impl TerminalScreen {
    /// Clear the active `RemoteHost` stamp (e.g., when the local PTY returns from SSH to its
    /// local login shell so subsequent local lines are not stamped with a stale remote host).
    pub fn clear_current_host(&mut self) {
        self.current_host_id = 0;
    }

    fn snapshot_abs_row(&self, abs_line: u64) -> Option<RowSnapshot> {
        let evicted = self.scrollback.evicted_lines();
        let sb_len = self.scrollback.len() as u64;
        let screen_top = evicted + sb_len;
        let screen_end = screen_top + self.rows() as u64;
        let cols = self.cols();
        if abs_line < evicted || abs_line >= screen_end || cols == 0 {
            return None;
        }
        if abs_line < screen_top {
            if self.modes.contains(TermModes::ALT_SCREEN) {
                return None;
            }
            let sb_idx = (abs_line - evicted) as usize;
            let mut cells = vec![Cell::BLANK; cols];
            let meta = self.scrollback.copy_line_padded(sb_idx, &mut cells)?;
            Some(RowSnapshot {
                abs_line,
                cells,
                host_id: meta.host_id,
                cwd_id: meta.cwd_id,
                wrapped: meta.wrapped(),
                screen_row: None,
            })
        } else {
            let r = (abs_line - screen_top) as usize;
            let grid = self.active_grid();
            let meta = grid.meta(r);
            Some(RowSnapshot {
                abs_line,
                cells: grid.row(r).to_vec(),
                host_id: meta.host_id,
                cwd_id: meta.cwd_id,
                wrapped: meta.wrapped(),
                screen_row: Some(r),
            })
        }
    }

    /// Detect vertical split-pane borders (`│`, `┃`, `║`, etc.) bounding `col` on `clicked_row`,
    /// confirmed on at least one immediately adjacent row.
    fn detect_pane_horizontal_bounds(
        &self,
        clicked: &RowSnapshot,
        col: usize,
        min_abs: u64,
        max_abs: u64,
    ) -> (usize, usize) {
        let cols = clicked.cells.len();
        if cols == 0 || col >= cols || is_vertical_border_char(clicked.cells[col].ch) {
            return (0, cols);
        }
        let above = if clicked.abs_line > min_abs {
            self.snapshot_abs_row(clicked.abs_line - 1)
        } else {
            None
        };
        let below = if clicked.abs_line < max_abs {
            self.snapshot_abs_row(clicked.abs_line + 1)
        } else {
            None
        };
        let confirmed_border = |x: usize| -> bool {
            if !is_vertical_border_char(clicked.cells[x].ch) {
                return false;
            }
            let above_ok = above
                .as_ref()
                .and_then(|r| r.cells.get(x))
                .is_some_and(|c| is_vertical_border_continuation(c.ch));
            let below_ok = below
                .as_ref()
                .and_then(|r| r.cells.get(x))
                .is_some_and(|c| is_vertical_border_continuation(c.ch));
            above_ok || below_ok
        };

        let mut left = 0usize;
        for x in (0..col).rev() {
            if confirmed_border(x) {
                left = x + 1;
                break;
            }
        }
        let mut right = cols;
        for x in (col + 1)..cols {
            if confirmed_border(x) {
                right = x;
                break;
            }
        }
        (left, right)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_cells_range(
        &self,
        cells: &[Cell],
        start_col: usize,
        end_col: usize,
        target_col: Option<usize>,
        out: &mut String,
        char_count: &mut usize,
        out_byte_offset: &mut Option<usize>,
        out_char_index: &mut Option<usize>,
    ) {
        let clamped_start = start_col.min(cells.len());
        let clamped_end = end_col.min(cells.len());
        let adjusted_target = target_col.map(|mut tc| {
            if tc >= clamped_end {
                tc = clamped_end;
            } else if tc < clamped_start {
                tc = clamped_start;
            } else if cells[tc].flags.contains(CellFlags::WIDE_SPACER) && tc > clamped_start {
                tc -= 1;
            }
            tc
        });

        for (offset, &cell) in cells[clamped_start..clamped_end].iter().enumerate() {
            let c = clamped_start + offset;
            if cell.flags.contains(CellFlags::WIDE_SPACER) {
                continue;
            }
            if adjusted_target == Some(c) && out_byte_offset.is_none() {
                *out_byte_offset = Some(out.len());
                *out_char_index = Some(*char_count);
            }
            out.push(if cell.ch == '\0' { ' ' } else { cell.ch });
            *char_count += 1;
            if let Some(tail) = self.cell_grapheme_tail(&cell) {
                out.push_str(tail);
                *char_count += tail.chars().count();
            }
        }
        if adjusted_target.is_some() && out_byte_offset.is_none() {
            *out_byte_offset = Some(out.len());
            *out_char_index = Some(*char_count);
        }
    }

    /// Extract the full soft-wrapped logical line and exact clicked offsets for Cmd+Click at `(vis_row, col)`.
    pub fn extract_clicked_line(&self, vis_row: usize, col: usize) -> Option<ClickedLineContext> {
        let cols = self.cols();
        let rows = self.rows();
        if cols == 0 || rows == 0 || vis_row >= rows {
            return None;
        }
        let col = col.min(cols - 1);
        let is_alt = self.modes.contains(TermModes::ALT_SCREEN);
        let evicted = self.scrollback.evicted_lines();
        let screen_top = self.screen_top_abs_line();
        let screen_end = screen_top + rows as u64;
        if screen_end <= evicted {
            return None;
        }
        let min_abs = if is_alt { screen_top } else { evicted };
        let max_abs = screen_end - 1;
        let clicked_abs = self.visible_abs_line(vis_row).clamp(min_abs, max_abs);
        let clicked = self.snapshot_abs_row(clicked_abs)?;

        let osc8_url = clicked
            .cells
            .get(col)
            .and_then(|c| self.cell_hyperlink_url(c).map(ToOwned::to_owned));
        let mut explicit_artifact = self
            .artifacts_at_abs_line(clicked_abs)
            .and_then(|arts| arts.iter().find(|a| col >= a.start_col && col < a.end_col).cloned());

        let (pane_left, pane_right) =
            self.detect_pane_horizontal_bounds(&clicked, col, min_abs, max_abs);

        // Single-row fallback text & offsets inside `[pane_left, pane_right)`.
        let single_end = trim_trailing_spaces_in_range(&clicked.cells, pane_left, pane_right);
        let mut single_row_text = String::with_capacity(single_end.saturating_sub(pane_left));
        let mut single_chars = 0usize;
        let mut single_byte_off = None;
        let mut single_char_idx = None;
        self.append_cells_range(
            &clicked.cells,
            pane_left,
            single_end,
            Some(col),
            &mut single_row_text,
            &mut single_chars,
            &mut single_byte_off,
            &mut single_char_idx,
        );

        // Walk upward to find wrapped ancestor rows.
        let mut above_rows: Vec<RowSnapshot> = Vec::new();
        let mut above_joins: Vec<WrapJoin> = Vec::new();
        let mut cur_abs = clicked_abs;
        for _ in 0..MAX_WRAP_SPAN_ROWS {
            if cur_abs <= min_abs {
                break;
            }
            let Some(prev) = self.snapshot_abs_row(cur_abs - 1) else {
                break;
            };
            let cur_ref = above_rows.last().unwrap_or(&clicked);
            let join = classify_wrap_join(
                &prev, cur_ref, pane_left, pane_right, cols, rows, is_alt,
            );
            if join == WrapJoin::None {
                break;
            }
            cur_abs -= 1;
            above_joins.push(join);
            above_rows.push(prev);
        }
        above_rows.reverse();
        above_joins.reverse();

        // Walk downward to find wrapped continuation rows.
        let mut below_rows: Vec<RowSnapshot> = Vec::new();
        let mut below_joins: Vec<WrapJoin> = Vec::new();
        let mut down_abs = clicked_abs;
        for _ in 0..MAX_WRAP_SPAN_ROWS {
            if down_abs >= max_abs {
                break;
            }
            let Some(next) = self.snapshot_abs_row(down_abs + 1) else {
                break;
            };
            let prev_ref = below_rows.last().unwrap_or(&clicked);
            let join = classify_wrap_join(
                prev_ref, &next, pane_left, pane_right, cols, rows, is_alt,
            );
            if join == WrapJoin::None {
                break;
            }
            down_abs += 1;
            below_joins.push(join);
            below_rows.push(next);
        }

        // Assemble ordered rows and joins: `[above_rows..., clicked, below_rows...]`.
        let clicked_idx = above_rows.len();
        let mut all_rows = above_rows;
        all_rows.push(clicked);
        all_rows.extend(below_rows);

        let mut all_joins = above_joins;
        all_joins.extend(below_joins);

        let mut host_id = all_rows[clicked_idx].host_id;
        let mut cwd_id = all_rows[clicked_idx].cwd_id;
        if host_id == 0 {
            for r in all_rows[..clicked_idx].iter().rev() {
                if r.host_id != 0 {
                    host_id = r.host_id;
                    break;
                }
            }
        }
        if cwd_id == 0 {
            for r in all_rows[..clicked_idx].iter().rev() {
                if r.cwd_id != 0 {
                    cwd_id = r.cwd_id;
                    break;
                }
            }
        }

        // If an explicit `OSC 1337;Artifact=` started on an earlier row of this soft-wrapped
        // logical line and wrapped onto the clicked row, resolve it by logical column offset.
        if explicit_artifact.is_none() && clicked_idx > 0 && pane_left == 0 && pane_right == cols {
            for idx in (0..clicked_idx).rev() {
                let row_delta = clicked_idx - idx;
                let logical_col = row_delta * cols + col;
                if let Some(found) = self
                    .artifacts_at_abs_line(all_rows[idx].abs_line)
                    .and_then(|arts| {
                        arts.iter()
                            .find(|a| logical_col >= a.start_col && logical_col < a.end_col)
                            .cloned()
                    })
                {
                    explicit_artifact = Some(found);
                    break;
                }
            }
        }

        let mut text = String::with_capacity(all_rows.len() * (pane_right - pane_left));
        let mut char_count = 0usize;
        let mut clicked_byte_off = None;
        let mut clicked_char_idx = None;
        let num_rows = all_rows.len();
        for (idx, row) in all_rows.iter().enumerate() {
            let row_start = if idx == 0 {
                pane_left
            } else {
                match all_joins[idx - 1] {
                    WrapJoin::Padded { next_start, .. } => next_start,
                    _ => pane_left,
                }
            };
            let row_end = if idx + 1 < num_rows {
                match all_joins[idx] {
                    WrapJoin::Padded { prev_end, .. } => prev_end,
                    _ => pane_right,
                }
            } else {
                trim_trailing_spaces_in_range(&row.cells, row_start, pane_right)
            };
            let target = if idx == clicked_idx { Some(col) } else { None };
            self.append_cells_range(
                &row.cells,
                row_start,
                row_end,
                target,
                &mut text,
                &mut char_count,
                &mut clicked_byte_off,
                &mut clicked_char_idx,
            );
        }

        Some(ClickedLineContext {
            text,
            byte_offset: clicked_byte_off.unwrap_or(0),
            char_index: clicked_char_idx.unwrap_or(0),
            single_row_text,
            single_row_byte_offset: single_byte_off.unwrap_or(0),
            single_row_char_index: single_char_idx.unwrap_or(0),
            host_id,
            cwd_id,
            osc8_url,
            explicit_artifact,
        })
    }
}
