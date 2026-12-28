//! `references` as one named statement (spec 11 T17, DEL-08, PC-3): every occurrence of the
//! node `?2` at the view without a role of `?3`, each projected as its enclosing node (the
//! file node when no symbol encloses it) with the site after the node's columns.
//!
//! ```text
//!   code_occurrences(id) ==> (enclosing node row, site, path, file test flag) ==> groups
//! ```

use std::collections::BTreeMap;

use kaban_core::SqlValue;

use super::{NODE_CELLS, SqliteCodeReader, int, node_row, range, text, text_arg};
use crate::error::ReadError;
use crate::reader::{NodeRow, ReferenceGroup, ReferenceSite, RowId};
use crate::{ROLE_DEFINITION, ROLE_TEST};

/// The occurrences of `?2` with no role bit of `?3`: the enclosing node's row, then the site's
/// range, roles, document path and whether that document is a test file.
pub const REFERENCE_SITES: &str = node_rows!(
    "SELECT coalesce(o.enclosing, o.file) AS id, o.start_line AS sl, o.start_col AS sc, \
     o.end_line AS el, o.end_col AS ec, o.roles AS roles, f.path AS site_path, \
     fc.is_test AS file_test FROM code_occurrences(?2) AS o \
     JOIN \"code:CodeFile\" AS f ON f.id = o.file JOIN code_node(o.file) AS fc \
     WHERE (o.roles & ?3) = 0",
    "TRUE",
    ", src.sl, src.sc, src.el, src.ec, src.roles, src.site_path, src.file_test"
);

/// One occurrence: its enclosing node, its site and whether its document is a test file.
fn site(row: &[SqlValue]) -> Result<(NodeRow, ReferenceSite, bool), ReadError> {
    let enclosing = node_row(row)?;
    let malformed = ReadError::Malformed { column: "site" };
    let [sl, sc, el, ec, roles, path, file_test] = row.get(NODE_CELLS..).unwrap_or_default() else {
        return Err(malformed);
    };
    let site = range(&[sl.clone(), sc.clone(), el.clone(), ec.clone()])?.ok_or(malformed)?;
    let site = ReferenceSite {
        site,
        path: text(path).ok_or(ReadError::Malformed { column: "path" })?,
        roles: int(roles)
            .and_then(|r| u32::try_from(r).ok())
            .ok_or(ReadError::Malformed { column: "roles" })?,
    };
    Ok((enclosing, site, int(file_test).unwrap_or(0) != 0))
}

/// The reference sites of `id` grouped by enclosing node, groups by `(path, ref)` and sites by
/// `(path, range)`; a site in a test file, in a test item or with the test role only when
/// `include_tests`.
pub(super) fn references(
    reader: &SqliteCodeReader,
    id: &RowId,
    include_tests: bool,
) -> Result<Vec<ReferenceGroup>, ReadError> {
    let args = [
        text_arg(id.as_str()),
        SqlValue::Integer(i64::from(ROLE_DEFINITION)),
    ];
    let (sites, _) = reader.page(REFERENCE_SITES, &args, site)?;
    let mut groups: BTreeMap<RowId, ReferenceGroup> = BTreeMap::new();
    for (enclosing, site, file_test) in sites {
        let test = file_test || enclosing.is_test || site.roles & ROLE_TEST != 0;
        if test && !include_tests {
            continue;
        }
        groups
            .entry(enclosing.id.clone())
            .or_insert_with(|| ReferenceGroup {
                enclosing,
                sites: Vec::new(),
            })
            .sites
            .push(site);
    }
    let mut groups: Vec<ReferenceGroup> = groups.into_values().collect();
    for g in &mut groups {
        g.sites.sort_by(|a, b| {
            let at =
                |s: &ReferenceSite| (s.path.clone(), s.site.sl, s.site.sc, s.site.el, s.site.ec);
            at(a).cmp(&at(b))
        });
    }
    groups.sort_by(|a, b| {
        (a.enclosing.path.as_deref(), &a.enclosing.r#ref)
            .cmp(&(b.enclosing.path.as_deref(), &b.enclosing.r#ref))
    });
    Ok(groups)
}
