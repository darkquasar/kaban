//! The node lookups as named statements (spec 11 T17, DEL-08, PC-3): each selects the ids of
//! the code rows it asks for, then [`node_rows!`] projects every one present at the
//! statement's code view with its per-commit facts (`code_node`), its file's path and
//! language and its snippet, in `(path, ref)` order. Run one at `code@<sha>` through `query`
//! for the rows the code tools read; `?1` is the page offset (`0` for the first page).
//!
//! A row's per-commit answer never reads the row's latest `path`: the file comes from the
//! view's `code_node` fact, and a symbol's name and label are the ones the view recorded.
//! Key lookups use the indexed `key` column; name lookups of locals and files the indexed
//! `name`.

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

/// The symbols whose normalised key is `?2` and that the view defines in a file
/// (`symbol_unique`): external at a commit is the view's fact, not the row's latest flag.
pub const SYMBOL_BY_KEY: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" WHERE key = ?2",
    "c.file IS NOT NULL"
);

/// Every row whose display name is `?2`, whatever its kind, label or `external` flag. A
/// symbol's name is the one its view recorded (`code_node`'s `name`): its row holds only the
/// latest import's, and no index holds a view's names, so every symbol row is a candidate;
/// locals and files match their indexed row name.
pub const BY_NAME: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" \
     UNION ALL SELECT id FROM \"code:CodeLocal\" WHERE name = ?2 \
     UNION ALL SELECT id FROM \"code:CodeFile\" WHERE name = ?2",
    "(src.s_id IS NULL OR c.name = ?2)"
);

/// The symbols and locals labelled `?2` and named `?3`, a symbol's name and label the ones its
/// view recorded (as [`BY_NAME`]).
pub const BY_LABEL_NAME: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" \
     UNION ALL SELECT id FROM \"code:CodeLocal\" WHERE name = ?3 AND label = ?2",
    "(src.s_id IS NULL OR (c.name = ?3 AND c.label = ?2))"
);

/// Every node defined in the file `?2` at the view.
pub const NODES_IN_FILE: &str = node_rows!("SELECT id FROM code_nodes_in_file(?2)", "TRUE");

/// The nodes of the file `?2` whose definition range touches the inclusive 0-based lines `?3`
/// to `?4` (`by_path_line` with `?3 = ?4`).
pub const NODES_IN_LINES: &str =
    node_rows!("SELECT id FROM code_nodes_in_ranges(?2, ?3, ?4)", "TRUE");

/// The innermost non-local nodes of the file row with the public id `?2` whose enclosing
/// range touches the inclusive 0-based lines `?3` to `?4` (`nodes_in_enclosing_ranges`, one
/// statement per interval; GIT-04: a candidate holding another's range is dropped).
pub const NODES_ENCLOSING_FILE_LINES: &str = node_rows!(
    "SELECT r.id FROM \"code:CodeFile\" AS cf \
     JOIN code_nodes_enclosing(cf.path, ?3, ?4) AS r WHERE cf.id = ?2",
    "TRUE"
);

/// The view's import meta: one row, its JSON object as text.
pub const META: &str = "SELECT meta FROM code_meta()";

/// A constant one-row statement that reads nothing: the fixed cost of one statement at the
/// store's call boundary, measured beside a lookup.
pub const CONSTANT: &str = "SELECT 1";

/// Whether the project holds any code file row at all (a statement at `main`): without one
/// no code view can resolve.
pub const ANY_CODE: &str = "SELECT 1 FROM \"code:CodeFile\" LIMIT 1";
