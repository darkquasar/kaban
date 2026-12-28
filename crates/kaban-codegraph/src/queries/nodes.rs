//! The node lookups as named statements (spec 11 T17, DEL-08, PC-3): each selects the ids of
//! the code rows it asks for, then [`node_rows!`] projects every one present at the
//! statement's code view with its per-commit facts (`code_node`), its file's path and
//! language and its snippet, in `(path, ref)` order. Run one at `code@<sha>` through `query`
//! for the rows the code tools read; `?1` is the page offset (`0` for the first page).
//!
//! A row's per-commit answer never reads the row's latest `path`: the file comes from the
//! view's `code_node` fact. Exact-name lookups use the indexed `name` and `key` columns.

/// Project the rows whose ids `$source` selects (one column, `id`), present at the view, in
/// `(path, ref)` order from the page offset `?1`; `$filter` narrows the projected rows further
/// (`c` is the node's `code_node` row, `TRUE` for none).
macro_rules! node_rows {
    ($source:literal, $filter:literal) => {
        concat!(
            "SELECT src.id, ",
            "CASE WHEN s.id IS NOT NULL THEN 'symbol' WHEN l.id IS NOT NULL THEN 'local' ",
            "ELSE 'file' END AS kind, ",
            "coalesce(s.key, l.key, f.key) AS key, ",
            "CASE WHEN s.id IS NOT NULL THEN s.label WHEN l.id IS NOT NULL THEN l.label ",
            "ELSE 'File' END AS label, ",
            "coalesce(s.name, l.name, f.name) AS name, s.signature, s.doc, ",
            "coalesce(s.external, 0) AS external, f.id AS file_id, f.path AS path, ",
            "c.def_start_line, c.def_start_col, c.def_end_line, c.def_end_col, ",
            "c.enc_start_line, c.enc_start_col, c.enc_end_line, c.enc_end_col, ",
            "c.raw, fc.language, c.is_test, sn.snippet, ",
            "CASE WHEN s.id IS NOT NULL THEN 'scip:' || c.raw ",
            "WHEN l.id IS NOT NULL THEN 'local:' || f.path || ':' || c.raw ",
            "ELSE 'file:' || f.path END AS ref ",
            "FROM (",
            $source,
            ") AS src ",
            "JOIN code_node(src.id) AS c ",
            "LEFT JOIN \"code:Symbol\" AS s ON s.id = src.id ",
            "LEFT JOIN \"code:CodeLocal\" AS l ON l.id = src.id ",
            "LEFT JOIN \"code:CodeFile\" AS f ON f.id = coalesce(c.file, src.id) ",
            "LEFT JOIN code_node(coalesce(c.file, src.id)) AS fc ",
            "LEFT JOIN code_snippet(src.id) AS sn ",
            "WHERE c.present = 1 AND (",
            $filter,
            ") ORDER BY path, ref LIMIT -1 OFFSET ?1"
        )
    };
}

/// The symbol whose normalised key is `?2` and whose raw SCIP symbol at the view is `?3`
/// (`node` for a `scip:` ref: the indexed key, then the view's exact raw).
pub const NODE_BY_SCIP: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" WHERE key = ?2",
    "c.raw = ?3"
);

/// The document-local symbol of the file `?2` whose raw symbol at the view is `?3` (`node` for
/// a `local:` ref: the file's locals by their key prefix `<path>:`, then the exact raw).
pub const NODE_BY_LOCAL: &str = node_rows!(
    "SELECT id FROM \"code:CodeLocal\" WHERE key > ?2 || ':' AND key < ?2 || ';' AND path = ?2",
    "c.raw = ?3"
);

/// The file at the path `?2` (`node` for a `file:` ref).
pub const NODE_BY_FILE: &str =
    node_rows!("SELECT id FROM \"code:CodeFile\" WHERE path = ?2", "TRUE");

/// The row with the public id `?2`.
pub const NODE_BY_ID: &str = node_rows!("SELECT ?2 AS id", "TRUE");

/// The non-external symbols whose normalised key is `?2` (`symbol_unique`).
pub const SYMBOL_BY_KEY: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" WHERE key = ?2 AND external = 0",
    "TRUE"
);

/// Every row whose display name is `?2`, whatever its kind, label or `external` flag.
pub const BY_NAME: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" WHERE name = ?2 \
     UNION ALL SELECT id FROM \"code:CodeLocal\" WHERE name = ?2 \
     UNION ALL SELECT id FROM \"code:CodeFile\" WHERE name = ?2",
    "TRUE"
);

/// The symbols and locals labelled `?2` and named `?3`.
pub const BY_LABEL_NAME: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" WHERE name = ?3 AND label = ?2 \
     UNION ALL SELECT id FROM \"code:CodeLocal\" WHERE name = ?3 AND label = ?2",
    "TRUE"
);

/// Every node defined in the file `?2` at the view.
pub const NODES_IN_FILE: &str = node_rows!("SELECT id FROM code_nodes_in_file(?2)", "TRUE");

/// The nodes of the file `?2` whose definition range touches the inclusive 0-based lines `?3`
/// to `?4` (`by_path_line` with `?3 = ?4`).
pub const NODES_IN_LINES: &str =
    node_rows!("SELECT id FROM code_nodes_in_ranges(?2, ?3, ?4)", "TRUE");

/// [`NODES_IN_LINES`] for the file row with the public id `?2` (`nodes_in_ranges`, one
/// statement per interval).
pub const NODES_IN_FILE_LINES: &str = node_rows!(
    "SELECT r.id FROM \"code:CodeFile\" AS cf \
     JOIN code_nodes_in_ranges(cf.path, ?3, ?4) AS r WHERE cf.id = ?2",
    "TRUE"
);

/// The view's import meta: one row, its JSON object as text.
pub const META: &str = "SELECT meta FROM code_meta()";

/// Whether the project holds any code file row at all (a statement at `main`): without one
/// no code view can resolve.
pub const ANY_CODE: &str = "SELECT 1 FROM \"code:CodeFile\" LIMIT 1";
