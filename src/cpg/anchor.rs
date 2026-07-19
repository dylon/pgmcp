//! Anchoring the ephemeral libcpg [`CodePropertyGraph`] back to pgmcp's
//! persistent line/column model.
//!
//! libcpg's [`TreeSitterCpgBuilder`](libcpg::TreeSitterCpgBuilder) records each
//! node's [`SourceRange`](libcpg::SourceRange) with **byte offsets only** — the
//! `start_line`/`start_col`/… fields are left `0` (see
//! `libcpg::SourceRange::from_bytes`, invoked at `builder/tree_sitter.rs:218`).
//! The join between the CPG and pgmcp's `symbol_occurrences` / `file_symbols`
//! tables is therefore purely a *source range* one (§7.3 of the P7 design): this
//! module converts a node's byte offset into a 1-based line + 0-based (UTF-8
//! character) column, extracts the source-line snippet, and picks the CPG node
//! that a `(line, col[, variable])` slice/flow criterion refers to.
//!
//! Everything here is pure (no DB, no async), so the range↔line math is unit
//! tested directly.

use libcpg::{CpgNodeKind, NodeId};

use super::Cpg;

/// A precomputed newline index over a source string, giving O(log n) byte↔line
/// mapping and O(1) line-slice extraction. Owns only a `Vec<u32>` of line-start
/// byte offsets, so it survives independently of the borrowed source.
#[derive(Debug, Clone)]
pub struct LineIndex {
    /// Byte offset of the first character of each line. `line_starts[0] == 0`;
    /// `line_starts.len()` == number of lines (+1 past a trailing newline).
    line_starts: Vec<u32>,
    /// Total byte length of the indexed source (clamp bound).
    len: u32,
}

impl LineIndex {
    /// Builds the newline index for `source`.
    pub fn new(source: &str) -> Self {
        let newlines = source.bytes().filter(|&b| b == b'\n').count();
        let mut line_starts = Vec::with_capacity(newlines + 1);
        line_starts.push(0u32);
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push((i as u32) + 1);
            }
        }
        Self {
            line_starts,
            len: source.len() as u32,
        }
    }

    /// Maps a byte offset to a `(line, col)` pair: `line` is 1-based (editor
    /// convention, matching the P7 tool output), `col` is a 0-based UTF-8
    /// *character* offset within the line.
    pub fn line_col(&self, source: &str, byte: u32) -> (u32, u32) {
        let byte = byte.min(self.len);
        // Greatest index whose line_start <= byte.
        let idx = self
            .line_starts
            .partition_point(|&start| start <= byte)
            .saturating_sub(1);
        let line_start = self.line_starts[idx];
        let col = source
            .get(line_start as usize..byte as usize)
            .map(|s| s.chars().count() as u32)
            .unwrap_or(0);
        (idx as u32 + 1, col)
    }

    /// Maps a `(line, col)` pair (1-based line, 0-based char column) to a byte
    /// offset. A column past the end of the line clamps to the line's end.
    pub fn offset(&self, source: &str, line: u32, col: u32) -> u32 {
        let li = line.saturating_sub(1) as usize;
        let Some(&line_start) = self.line_starts.get(li) else {
            return self.len;
        };
        let line_start = line_start as usize;
        let line_end = self
            .line_starts
            .get(li + 1)
            .map(|&s| (s as usize).saturating_sub(1))
            .unwrap_or(source.len())
            .min(source.len());
        let line_slice = source.get(line_start..line_end).unwrap_or("");
        let byte_in_line = line_slice
            .char_indices()
            .nth(col as usize)
            .map(|(o, _)| o)
            .unwrap_or(line_slice.len());
        (line_start + byte_in_line) as u32
    }

    /// Returns the trimmed text of `line` (1-based), excluding its newline.
    pub fn line_text(&self, source: &str, line: u32) -> String {
        let li = line.saturating_sub(1) as usize;
        let Some(&start) = self.line_starts.get(li) else {
            return String::new();
        };
        let start = start as usize;
        let end = self
            .line_starts
            .get(li + 1)
            .map(|&s| (s as usize).saturating_sub(1))
            .unwrap_or(source.len())
            .min(source.len());
        source.get(start..end).unwrap_or("").trim().to_string()
    }
}

/// Returns the `(line, col)` of a CPG node's start, or `None` if the node id is
/// unknown.
pub fn node_line_col(cpg: &Cpg, node: NodeId) -> Option<(u32, u32)> {
    let n = cpg.graph.node(node)?;
    Some(cpg.line_index.line_col(&cpg.source, n.range.start))
}

/// Returns the trimmed source-line snippet a CPG node sits on.
pub fn node_snippet(cpg: &Cpg, node: NodeId) -> String {
    match cpg.graph.node(node) {
        Some(n) => {
            let (line, _) = cpg.line_index.line_col(&cpg.source, n.range.start);
            cpg.line_index.line_text(&cpg.source, line)
        }
        None => String::new(),
    }
}

/// A stable, human-facing name for a CPG node kind (matches the `NodeKindTag`
/// vocabulary the `structural_pattern_search` tool accepts, extended with the
/// statement/expression kinds `NodeKindTag` collapses to `Unknown`).
pub fn kind_str(kind: &CpgNodeKind) -> &'static str {
    match kind {
        CpgNodeKind::Root => "Root",
        CpgNodeKind::Module { .. } => "Module",
        CpgNodeKind::Class { .. } => "Class",
        CpgNodeKind::Struct { .. } => "Struct",
        CpgNodeKind::Enum { .. } => "Enum",
        CpgNodeKind::Trait { .. } => "Trait",
        CpgNodeKind::Impl { .. } => "Impl",
        CpgNodeKind::Function { .. } => "Function",
        CpgNodeKind::Parameter { .. } => "Parameter",
        CpgNodeKind::Block { .. } => "Block",
        CpgNodeKind::Variable { .. } => "Variable",
        CpgNodeKind::Field { .. } => "Field",
        CpgNodeKind::Return => "Return",
        CpgNodeKind::If => "If",
        CpgNodeKind::Else => "Else",
        CpgNodeKind::While => "While",
        CpgNodeKind::For => "For",
        CpgNodeKind::Loop => "Loop",
        CpgNodeKind::Match => "Match",
        CpgNodeKind::MatchArm => "MatchArm",
        CpgNodeKind::Break => "Break",
        CpgNodeKind::Continue => "Continue",
        CpgNodeKind::Throw => "Throw",
        CpgNodeKind::Try => "Try",
        CpgNodeKind::Catch => "Catch",
        CpgNodeKind::Finally => "Finally",
        CpgNodeKind::BinaryOp { .. } => "BinaryOp",
        CpgNodeKind::UnaryOp { .. } => "UnaryOp",
        CpgNodeKind::Assignment { .. } => "Assignment",
        CpgNodeKind::Call { .. } => "Call",
        CpgNodeKind::MemberAccess { .. } => "MemberAccess",
        CpgNodeKind::IndexAccess => "IndexAccess",
        CpgNodeKind::Identifier { .. } => "Identifier",
        CpgNodeKind::Literal { .. } => "Literal",
        CpgNodeKind::Lambda { .. } => "Lambda",
        CpgNodeKind::Await => "Await",
        CpgNodeKind::Yield => "Yield",
        CpgNodeKind::TypeAnnotation { .. } => "TypeAnnotation",
        CpgNodeKind::GenericParam { .. } => "GenericParam",
        CpgNodeKind::Comment { .. } => "Comment",
        CpgNodeKind::Import { .. } => "Import",
        CpgNodeKind::Attribute { .. } => "Attribute",
        CpgNodeKind::Macro { .. } => "Macro",
        CpgNodeKind::Error { .. } => "Error",
        CpgNodeKind::Unknown { .. } => "Unknown",
    }
}

/// Picks the CPG node a `(line, col[, variable])` criterion refers to.
///
/// When `variable` is supplied, prefers the named node (`Identifier`,
/// `Variable`, `Parameter`, `MemberAccess`, …) sitting on `line` nearest the
/// requested column — the natural anchor for "slice on `buf` at line 42".
/// Otherwise (or when the named node is not on that line) falls back to the
/// innermost node covering the byte offset, then to the smallest node that
/// *starts* on the line.
pub fn find_criterion(
    cpg: &Cpg,
    line: u32,
    col: Option<u32>,
    variable: Option<&str>,
) -> Option<NodeId> {
    let off = cpg.line_index.offset(&cpg.source, line, col.unwrap_or(0));

    if let Some(var) = variable.filter(|v| !v.is_empty()) {
        let mut best: Option<(NodeId, u32)> = None;
        for n in cpg.graph.nodes() {
            if n.name() != Some(var) {
                continue;
            }
            let (nl, _) = cpg.line_index.line_col(&cpg.source, n.range.start);
            if nl != line {
                continue;
            }
            let dist = (n.range.start as i64 - off as i64).unsigned_abs() as u32;
            match best {
                Some((_, best_dist)) if best_dist <= dist => {}
                _ => best = Some((n.id, dist)),
            }
        }
        if let Some((id, _)) = best {
            return Some(id);
        }
    }

    if let Some(n) = cpg.graph.node_at_offset(off) {
        return Some(n.id);
    }

    // Last resort: smallest node whose start lands on the requested line.
    cpg.graph
        .nodes()
        .filter(|n| cpg.line_index.line_col(&cpg.source, n.range.start).0 == line)
        .min_by_key(|n| n.range.len())
        .map(|n| n.id)
}

/// Joins a `file_symbols` row (`name`, `[start_line, end_line]`) to the enclosing
/// `libcpg` `Function` node — the P7c interprocedural anchor (design §2.3).
///
/// `libcpg` records only byte offsets on parsed nodes (leaving `SourceRange`'s
/// line fields `0`; see this module's header), so the function's 1-based start
/// line is derived from its byte offset via the [`LineIndex`]. Among functions
/// whose signature name equals `name`, the one whose derived start line is
/// nearest `start_line` wins (exact when the parse and the index agree; the
/// name-only fallback of design D5 when a same-named function is the only match).
pub fn function_node(cpg: &Cpg, name: &str, start_line: u32, _end_line: u32) -> Option<NodeId> {
    let mut best: Option<(NodeId, u64)> = None;
    for f in cpg.graph.functions() {
        if f.name() != Some(name) {
            continue;
        }
        let (fl, _) = cpg.line_index.line_col(&cpg.source, f.range.start);
        let dist = (fl as i64 - start_line as i64).unsigned_abs();
        match best {
            Some((_, best_dist)) if best_dist <= dist => {}
            _ => best = Some((f.id, dist)),
        }
    }
    best.map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_maps_byte_offsets() {
        let src = "fn a() {\n    let x = 1;\n    y(x);\n}\n";
        let idx = LineIndex::new(src);

        // Offset 0 is line 1, col 0.
        assert_eq!(idx.line_col(src, 0), (1, 0));

        // The `l` of `let` on line 2 (byte 9+4 = 13).
        let let_byte = src.find("let").expect("has let") as u32;
        assert_eq!(idx.line_col(src, let_byte), (2, 4));

        // The `y` of `y(x)` on line 3.
        let y_byte = src.find("y(x)").expect("has y(x)") as u32;
        assert_eq!(idx.line_col(src, y_byte), (3, 4));
    }

    #[test]
    fn offset_and_line_col_round_trip() {
        let src = "alpha\nbeta gamma\ndelta\n";
        let idx = LineIndex::new(src);
        for &(line, col) in &[(1u32, 0u32), (2, 5), (3, 4)] {
            let byte = idx.offset(src, line, col);
            assert_eq!(
                idx.line_col(src, byte),
                (line, col),
                "round trip ({line},{col})"
            );
        }
    }

    #[test]
    fn line_text_trims_and_excludes_newline() {
        let src = "  fn main() {  \n    body();\n}\n";
        let idx = LineIndex::new(src);
        assert_eq!(idx.line_text(src, 1), "fn main() {");
        assert_eq!(idx.line_text(src, 2), "body();");
    }

    #[test]
    fn utf8_columns_are_character_counts() {
        // A multibyte char before the target: `é` is 2 bytes but 1 column.
        let src = "let café = x;\n";
        let idx = LineIndex::new(src);
        let x_byte = src.rfind('x').expect("has x") as u32;
        let (line, col) = idx.line_col(src, x_byte);
        assert_eq!(line, 1);
        // "let café = " is 11 characters (c-a-f-é counts as 4 chars).
        assert_eq!(col, 11);
    }

    #[test]
    fn offset_past_line_end_clamps() {
        let src = "ab\ncd\n";
        let idx = LineIndex::new(src);
        // Column 99 on line 1 clamps to end of "ab" (byte 2).
        assert_eq!(idx.offset(src, 1, 99), 2);
    }
}
