//! Stored query reading and SQL reconstruction from MSysQueries.

use std::collections::BTreeMap;

use crate::catalog::{read_catalog, CatalogEntry};
use crate::data::{self, Value};
use crate::file::{FileError, PageReader};
use crate::format::ObjectType;
use crate::table;

// ---------------------------------------------------------------------------
// Attribute constants
// ---------------------------------------------------------------------------

const ATTR_TYPE: u8 = 1;
const ATTR_PARAMETER: u8 = 2;
const ATTR_FLAG: u8 = 3;
const ATTR_TABLE: u8 = 5;
const ATTR_COLUMN: u8 = 6;
const ATTR_JOIN: u8 = 7;
const ATTR_WHERE: u8 = 8;
const ATTR_GROUPBY: u8 = 9;
const ATTR_HAVING: u8 = 10;
const ATTR_ORDERBY: u8 = 11;

// SELECT flag bits (from FLAG attribute row)
const SELECT_STAR: i16 = 0x01;
const DISTINCT: i16 = 0x02;
const OWNER_ACCESS: i16 = 0x04;
const DISTINCT_ROW: i16 = 0x08;
const TOP: i16 = 0x10;
const PERCENT: i16 = 0x20;

const UNION_FLAG: i16 = 0x02;
const APPEND_VALUE_FLAG: i16 = -0x8000; // 0x8000 as i16
const CROSSTAB_PIVOT_FLAG: i16 = 0x01;
const CROSSTAB_NORMAL_FLAG: i16 = 0x02;

const UNION_PART1: &str = "X7YZ_____1";
const UNION_PART2: &str = "X7YZ_____2";

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Query type, determined by the Flag field of the TYPE attribute row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryType {
    Select = 1,
    MakeTable = 2,
    Append = 3,
    Update = 4,
    Delete = 5,
    Crosstab = 6,
    Ddl = 7,
    Passthrough = 8,
    Union = 9,
}

impl QueryType {
    /// Every query type, in the order of the Flag of its type row.
    pub const ALL: [QueryType; 9] = [
        Self::Select,
        Self::MakeTable,
        Self::Append,
        Self::Update,
        Self::Delete,
        Self::Crosstab,
        Self::Ddl,
        Self::Passthrough,
        Self::Union,
    ];

    fn from_flag(flag: i16) -> Option<Self> {
        Self::ALL.into_iter().find(|&t| t as i16 == flag)
    }
}

/// A parsed query definition from MSysQueries.
#[derive(Debug, Clone)]
pub struct QueryDef {
    pub name: String,
    pub query_type: QueryType,
    /// Rows of MSysQueries could not be read. Which query they belonged to
    /// is not known, so any query may be missing some of its rows, and
    /// [`query_to_sql`] may give SQL with parts of it left out.
    pub incomplete: bool,
    rows: Vec<QueryRow>,
}

// ---------------------------------------------------------------------------
// Internal types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct QueryRow {
    attribute: u8,
    expression: Option<String>,
    name1: Option<String>,
    name2: Option<String>,
    flag: Option<i16>,
    extra: Option<i32>,
}

// ---------------------------------------------------------------------------
// Value extraction helpers
// ---------------------------------------------------------------------------

fn get_long(row: &[Value], idx: usize) -> Option<i32> {
    match row.get(idx) {
        Some(Value::Long(v)) => Some(*v),
        _ => None,
    }
}

fn get_byte(row: &[Value], idx: usize) -> Option<u8> {
    match row.get(idx) {
        Some(Value::Byte(v)) => Some(*v),
        _ => None,
    }
}

fn get_binary(row: &[Value], idx: usize) -> Option<&[u8]> {
    match row.get(idx) {
        Some(Value::Binary(b)) => Some(b),
        _ => None,
    }
}

fn get_text(row: &[Value], idx: usize) -> Option<&str> {
    match row.get(idx) {
        Some(Value::Text(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

fn get_int(row: &[Value], idx: usize) -> Option<i16> {
    match row.get(idx) {
        Some(Value::Int(v)) => Some(*v),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Query column resolution
// ---------------------------------------------------------------------------

struct QueryColumnIndexes {
    object_id: usize,
    attribute: usize,
    order: Option<usize>,
    name1: Option<usize>,
    name2: Option<usize>,
    expression: Option<usize>,
    flag: Option<usize>,
    extra: Option<usize>,
}

fn resolve_query_columns(columns: &[table::ColumnDef]) -> Result<QueryColumnIndexes, FileError> {
    let optional = |name| table::column_index(columns, name);
    Ok(QueryColumnIndexes {
        object_id: table::required_column(
            columns,
            "ObjectId",
            "MSysQueries missing ObjectId column",
        )?,
        attribute: table::required_column(
            columns,
            "Attribute",
            "MSysQueries missing Attribute column",
        )?,
        order: optional("Order"),
        name1: optional("Name1"),
        name2: optional("Name2"),
        expression: optional("Expression"),
        flag: optional("Flag"),
        extra: optional("LvExtra"),
    })
}

// ---------------------------------------------------------------------------
// RawRow — intermediate representation for grouping
// ---------------------------------------------------------------------------

struct RawRow {
    order: Vec<u8>,
    row: QueryRow,
}

// ---------------------------------------------------------------------------
// build_query_defs
// ---------------------------------------------------------------------------

fn build_query_defs(
    groups: BTreeMap<i32, Vec<RawRow>>,
    query_name_map: &BTreeMap<u32, String>,
) -> Vec<QueryDef> {
    let mut queries = Vec::new();
    for (object_id, mut raw_rows) in groups {
        raw_rows.sort_by(|a, b| a.order.cmp(&b.order));

        let page_key = (object_id as u32) & 0x00FF_FFFF;
        let Some(name) = query_name_map.get(&page_key).cloned() else {
            continue;
        };
        let Some(query_type) = query_type_of(&raw_rows, &name) else {
            continue;
        };

        queries.push(QueryDef {
            name,
            query_type,
            incomplete: false,
            rows: raw_rows.into_iter().map(|r| r.row).collect(),
        });
    }
    queries
}

/// The type of the query `name` of the rows `raw_rows`, by the Flag of its
/// type row; `None` for an embedded query, which has no type row.
fn query_type_of(raw_rows: &[RawRow], name: &str) -> Option<QueryType> {
    let type_row = raw_rows.iter().find(|r| r.row.attribute == ATTR_TYPE);
    match type_row
        .and_then(|r| r.row.flag)
        .and_then(QueryType::from_flag)
    {
        Some(qt) => Some(qt),
        // Embedded queries (~sq_ prefix) lack ATTR_TYPE; skip them.
        None if name.starts_with("~sq_") => None,
        None => Some(QueryType::Select),
    }
}

// ---------------------------------------------------------------------------
// read_queries
// ---------------------------------------------------------------------------

/// Read all query definitions from the MSysQueries system table.
///
/// Returns an empty `Vec` if the table does not exist.
pub fn read_queries(reader: &mut PageReader) -> Result<Vec<QueryDef>, FileError> {
    let catalog = read_catalog(reader)?;
    read_queries_in(reader, &catalog)
}

/// [`read_queries`] with the catalog already read, which it searches for
/// MSysQueries and the names of the queries rather than read it again.
pub fn read_queries_in(
    reader: &mut PageReader,
    catalog: &[CatalogEntry],
) -> Result<Vec<QueryDef>, FileError> {
    let Some(queries_entry) = catalog
        .iter()
        .find(|e| e.name == "MSysQueries" && e.object_type == ObjectType::Table)
    else {
        return Ok(Vec::new());
    };

    let tdef = table::read_table_def(reader, "MSysQueries", queries_entry.table_page)?;
    let result = data::read_table_rows(reader, &tdef)?;
    result.warn_skipped("MSysQueries");

    let ci = resolve_query_columns(&tdef.columns)?;

    let groups = group_query_rows(&result.rows, &ci);
    let mut queries = build_query_defs(groups, &query_names(catalog));
    if result.skipped_rows > 0 {
        for query in &mut queries {
            query.incomplete = true;
        }
    }
    Ok(queries)
}

/// The rows of MSysQueries grouped by their ObjectId.
fn group_query_rows(rows: &[Vec<Value>], ci: &QueryColumnIndexes) -> BTreeMap<i32, Vec<RawRow>> {
    let mut groups: BTreeMap<i32, Vec<RawRow>> = BTreeMap::new();
    for (object_id, raw) in rows.iter().filter_map(|row| raw_row(row, ci)) {
        groups.entry(object_id).or_default().push(raw);
    }
    groups
}

/// The names of the queries of the catalog, by their pages.
fn query_names(catalog: &[CatalogEntry]) -> BTreeMap<u32, String> {
    catalog
        .iter()
        .filter(|e| e.object_type == ObjectType::Query)
        .map(|e| (e.table_page, e.name.clone()))
        .collect()
}

/// The ObjectId of a row of MSysQueries and the row, or `None` when it has
/// no ObjectId or Attribute.
fn raw_row(row: &[Value], ci: &QueryColumnIndexes) -> Option<(i32, RawRow)> {
    let object_id = get_long(row, ci.object_id)?;
    let attribute = get_byte(row, ci.attribute)?;
    let text = |i: Option<usize>| i.and_then(|i| get_text(row, i)).map(str::to_string);
    let raw = RawRow {
        order: ci
            .order
            .and_then(|i| get_binary(row, i))
            .map(<[u8]>::to_vec)
            .unwrap_or_default(),
        row: QueryRow {
            attribute,
            expression: ci.expression.and_then(|i| query_expression(row, i)),
            name1: text(ci.name1),
            name2: text(ci.name2),
            flag: ci.flag.and_then(|i| get_int(row, i)),
            extra: ci.extra.and_then(|i| get_long(row, i)),
        },
    };
    Some((object_id, raw))
}

/// The expression at `i` of a row, without the NULs at its end; `None` when
/// that leaves nothing.
fn query_expression(row: &[Value], i: usize) -> Option<String> {
    let trimmed = get_text(row, i)?.trim_end_matches('\0');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

// ---------------------------------------------------------------------------
// query_to_sql — SQL restoration
// ---------------------------------------------------------------------------

/// Restore the SQL string for a query definition.
pub fn query_to_sql(qdef: &QueryDef) -> String {
    let mut builder = String::new();
    let supports_standard = !matches!(qdef.query_type, QueryType::Passthrough | QueryType::Ddl);

    if supports_standard {
        let params = format_parameters(&qdef.rows);
        if !params.is_empty() {
            builder.push_str("PARAMETERS ");
            builder.push_str(&params);
            builder.push_str(";\n");
        }
    }

    match qdef.query_type {
        QueryType::Select => sql_select(&mut builder, &qdef.rows),
        QueryType::Delete => sql_delete(&mut builder, &qdef.rows),
        QueryType::Update => sql_update(&mut builder, &qdef.rows),
        QueryType::Append => sql_append(&mut builder, &qdef.rows),
        QueryType::MakeTable => sql_make_table(&mut builder, &qdef.rows),
        QueryType::Crosstab => sql_crosstab(&mut builder, &qdef.rows),
        QueryType::Union => sql_union(&mut builder, &qdef.rows),
        QueryType::Passthrough => sql_passthrough(&mut builder, &qdef.rows),
        QueryType::Ddl => sql_ddl(&mut builder, &qdef.rows),
    }

    if supports_standard {
        if has_flag(&qdef.rows, OWNER_ACCESS) {
            builder.push_str("\nWITH OWNERACCESS OPTION");
        }
        builder.push(';');
    }

    builder
}

// ---------------------------------------------------------------------------
// Row access helpers
// ---------------------------------------------------------------------------

fn rows_by_attr(rows: &[QueryRow], attr: u8) -> Vec<&QueryRow> {
    rows.iter().filter(|r| r.attribute == attr).collect()
}

fn flag_row(rows: &[QueryRow]) -> Option<&QueryRow> {
    rows.iter().find(|r| r.attribute == ATTR_FLAG)
}

fn has_flag(rows: &[QueryRow], mask: i16) -> bool {
    flag_row(rows)
        .and_then(|r| r.flag)
        .map(|f| (f & mask) != 0)
        .unwrap_or(false)
}

fn type_row(rows: &[QueryRow]) -> Option<&QueryRow> {
    rows.iter().find(|r| r.attribute == ATTR_TYPE)
}

fn where_expr(rows: &[QueryRow]) -> Option<&str> {
    rows.iter()
        .find(|r| r.attribute == ATTR_WHERE)
        .and_then(|r| r.expression.as_deref())
}

fn having_expr(rows: &[QueryRow]) -> Option<&str> {
    rows.iter()
        .find(|r| r.attribute == ATTR_HAVING)
        .and_then(|r| r.expression.as_deref())
}

// ---------------------------------------------------------------------------
// Identifier quoting
// ---------------------------------------------------------------------------

/// Whether Access needs brackets around `s` as the name or alias of a table or
/// column: when it has special characters or is a reserved word.
fn needs_quoting(s: &str) -> bool {
    has_special_chars(s) || is_reserved_word(s)
}

fn has_special_chars(s: &str) -> bool {
    s.chars().any(|c| !c.is_ascii_alphanumeric() && c != '_')
}

fn is_quoted(s: &str) -> bool {
    s.len() >= 2 && s.starts_with('[') && s.ends_with(']')
}

fn to_quoted_expr(s: &str) -> String {
    if is_quoted(s) {
        s.to_string()
    } else {
        format!("[{}]", s.replace(']', "]]"))
    }
}

/// Quote an expression, splitting on '.' for identifiers.
fn to_optional_quoted(full_expr: &str, is_identifier: bool) -> String {
    if is_identifier {
        full_expr
            .split('.')
            .map(|part| {
                if needs_quoting(part) {
                    to_quoted_expr(part)
                } else {
                    part.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(".")
    } else if needs_quoting(full_expr) {
        to_quoted_expr(full_expr)
    } else {
        full_expr.to_string()
    }
}

/// The words Access does not take without brackets as the name or alias of a
/// table or column, or as the whole name of a parameter, sorted: those of its
/// reserved words, and of the names of types, with which the ACE engine (16.0)
/// rejects `SELECT a AS <word> FROM T`, `SELECT a FROM T AS <word>`,
/// `SELECT 1 FROM <word>` and `PARAMETERS <word> Long`. As a part of the name of
/// a parameter such as `Forms!Date` it takes them.
const RESERVED_WORDS: [&str; 86] = [
    "ALL",
    "ALPHANUMERIC",
    "AS",
    "ASC",
    "BIGINT",
    "BINARY",
    "BIT",
    "BY",
    "BYTE",
    "CHAR",
    "CURRENCY",
    "DATABASE",
    "DATE",
    "DATETIME",
    "DATETIME2",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DISTINCTROW",
    "DOUBLE",
    "FLOAT",
    "FLOAT4",
    "FLOAT8",
    "FROM",
    "GENERAL",
    "GROUP",
    "GUID",
    "HAVING",
    "IEEEDOUBLE",
    "IEEESINGLE",
    "IN",
    "INNER",
    "INSERT",
    "INT",
    "INTEGER",
    "INTEGER1",
    "INTEGER2",
    "INTEGER4",
    "INTO",
    "JOIN",
    "LEFT",
    "LEVEL",
    "LOGICAL",
    "LOGICAL1",
    "LONG",
    "LONGBINARY",
    "LONGCHAR",
    "LONGTEXT",
    "MONEY",
    "NOTE",
    "NUMBER",
    "NUMERIC",
    "ON",
    "OPTION",
    "ORDER",
    "OUTER",
    "OWNERACCESS",
    "PARAMETERS",
    "PERCENT",
    "PIVOT",
    "PROCEDURE",
    "REAL",
    "RIGHT",
    "SELECT",
    "SET",
    "SHORT",
    "SINGLE",
    "SMALLINT",
    "STRING",
    "TABLE",
    "TABLEID",
    "TEXT",
    "TIME",
    "TIMESTAMP",
    "TOP",
    "TRANSFORM",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "VALUE",
    "VALUES",
    "VARBINARY",
    "VARCHAR",
    "WHERE",
    "WITH",
    "YESNO",
];

fn is_reserved_word(name: &str) -> bool {
    RESERVED_WORDS
        .binary_search(&name.to_ascii_uppercase().as_str())
        .is_ok()
}

/// Quote the name of a parameter where Access needs it: each part of a name
/// such as `Forms!Main Form!ID`, split on '.' and '!' outside brackets, unless
/// it has its brackets already. A name with nothing on one side of a '.' or
/// '!', such as `Enter value!`, is not made of parts and is quoted whole, as is
/// a reserved word. Access keeps the brackets of a name in some files, and
/// leaves them out in others.
fn to_quoted_parameter(name: &str) -> String {
    let mut parts = Vec::new();
    let mut in_brackets = false;
    let mut start = 0;
    let mut chars = name.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '[' => in_brackets = true,
            // "]]" in brackets is a ']' of the name, not the end of them
            ']' if in_brackets && chars.next_if(|&(_, next)| next == ']').is_some() => {}
            ']' => in_brackets = false,
            '.' | '!' if !in_brackets => {
                parts.push((&name[start..i], Some(c)));
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push((&name[start..], None));

    let has_empty_part = parts.iter().any(|(part, _)| part.is_empty());
    if (has_empty_part && !name.contains('[')) || is_reserved_word(name) {
        return to_quoted_expr(name);
    }
    let mut quoted = String::with_capacity(name.len() + 2);
    for (part, separator) in parts {
        if has_special_chars(part) {
            quoted.push_str(&to_quoted_expr(part));
        } else {
            quoted.push_str(part);
        }
        quoted.extend(separator);
    }
    quoted
}

fn to_alias(alias: Option<&str>) -> String {
    match alias {
        Some(a) => format!(" AS {}", to_optional_quoted(a, false)),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// PARAMETERS clause
// ---------------------------------------------------------------------------

/// The names of the types of parameters, by the Flag of their rows.
const PARAMETER_TYPE_NAMES: [(i16, &str); 13] = [
    (0, "Value"),
    (1, "Bit"),
    (2, "Byte"),
    (3, "Short"),
    (4, "Long"),
    (5, "Currency"),
    (6, "IEEESingle"),
    (7, "IEEEDouble"),
    (8, "DateTime"),
    (9, "Binary"),
    (10, "Text"),
    (11, "LongBinary"),
    (15, "Guid"),
];

fn param_type_name(flag: i16) -> Option<&'static str> {
    PARAMETER_TYPE_NAMES
        .iter()
        .find(|&&(f, _)| f == flag)
        .map(|&(_, name)| name)
}

fn format_parameters(rows: &[QueryRow]) -> String {
    let param_rows = rows_by_attr(rows, ATTR_PARAMETER);
    let parts: Vec<String> = param_rows
        .iter()
        .filter_map(|r| {
            let name1 = r.name1.as_deref()?;
            let flag = r.flag?;
            let type_name = param_type_name(flag)?;
            let mut s = format!("{} {type_name}", to_quoted_parameter(name1));
            // TEXT type with extra size
            if flag == 10 {
                if let Some(extra) = r.extra {
                    if extra > 0 {
                        s.push_str(&format!("({extra})"));
                    }
                }
            }
            Some(s)
        })
        .collect();
    parts.join(", ")
}

// ---------------------------------------------------------------------------
// SELECT type modifier (DISTINCT, TOP, etc.)
// ---------------------------------------------------------------------------

fn get_select_type(rows: &[QueryRow]) -> String {
    if has_flag(rows, DISTINCT) {
        return "DISTINCT".to_string();
    }
    if has_flag(rows, DISTINCT_ROW) {
        return "DISTINCTROW".to_string();
    }
    if has_flag(rows, TOP) {
        let n = flag_row(rows)
            .and_then(|r| r.name1.as_deref())
            .unwrap_or("");
        let mut s = format!("TOP {n}");
        if has_flag(rows, PERCENT) {
            s.push_str(" PERCENT");
        }
        return s;
    }
    String::new()
}

// ---------------------------------------------------------------------------
// SELECT columns
// ---------------------------------------------------------------------------

fn get_select_columns(rows: &[QueryRow], filter: impl Fn(&QueryRow) -> bool) -> String {
    let column_rows = rows_by_attr(rows, ATTR_COLUMN);
    let mut parts: Vec<String> = column_rows
        .iter()
        .filter(|r| filter(r))
        .filter_map(|r| {
            let expr = r.expression.as_deref()?;
            let mut s = expr.to_string();
            s.push_str(&to_alias(r.name1.as_deref()));
            Some(s)
        })
        .collect();
    if has_flag(rows, SELECT_STAR) {
        parts.push("*".to_string());
    }
    parts.join(", ")
}

// ---------------------------------------------------------------------------
// GROUP BY
// ---------------------------------------------------------------------------

fn get_groupings(rows: &[QueryRow], filter: impl Fn(&QueryRow) -> bool) -> String {
    let gb_rows = rows_by_attr(rows, ATTR_GROUPBY);
    let parts: Vec<&str> = gb_rows
        .iter()
        .filter(|r| filter(r))
        .filter_map(|r| r.expression.as_deref())
        .collect();
    parts.join(", ")
}

// ---------------------------------------------------------------------------
// ORDER BY
// ---------------------------------------------------------------------------

fn get_orderings(rows: &[QueryRow]) -> String {
    let ob_rows = rows_by_attr(rows, ATTR_ORDERBY);
    let parts: Vec<String> = ob_rows
        .iter()
        .filter_map(|r| {
            let expr = r.expression.as_deref()?;
            let mut s = expr.to_string();
            if r.name1
                .as_deref()
                .map(|n| n.eq_ignore_ascii_case("D"))
                .unwrap_or(false)
            {
                s.push_str(" DESC");
            }
            Some(s)
        })
        .collect();
    parts.join(", ")
}

// ---------------------------------------------------------------------------
// FROM clause + JOIN building
// ---------------------------------------------------------------------------

enum TableSource {
    Simple {
        name: String,
        expr: String,
    },
    Join {
        from: Box<TableSource>,
        to: Box<TableSource>,
        join_type: i16,
        on_conditions: Vec<String>,
    },
}

impl TableSource {
    fn contains_table(&self, table: &str) -> bool {
        match self {
            TableSource::Simple { name, .. } => name.eq_ignore_ascii_case(table),
            TableSource::Join { from, to, .. } => {
                from.contains_table(table) || to.contains_table(table)
            }
        }
    }

    /// Adds `on`, a condition of a join of the tables `a` and `b`, to the
    /// innermost join that holds both, when that join is of the type `jtype`,
    /// as Access writes such a condition there.
    fn add_join_condition(&mut self, a: &str, b: &str, jtype: i16, on: &str) -> bool {
        if let TableSource::Join { from, to, .. } = self {
            for side in [from, to] {
                if side.contains_table(a) && side.contains_table(b) {
                    return side.add_join_condition(a, b, jtype, on);
                }
            }
        }
        self.same_join(jtype, on)
    }

    fn same_join(&mut self, jtype: i16, on: &str) -> bool {
        match self {
            TableSource::Join {
                join_type,
                on_conditions,
                ..
            } => {
                if *join_type == jtype {
                    // AND conditions are added in reverse order
                    on_conditions.insert(0, on.to_string());
                    true
                } else {
                    false
                }
            }
            TableSource::Simple { .. } => false,
        }
    }

    fn to_sql(&self, is_top_level: bool) -> String {
        match self {
            TableSource::Simple { expr, .. } => expr.clone(),
            TableSource::Join {
                from,
                to,
                join_type,
                on_conditions,
            } => {
                let join = format!(
                    "{}{}{} ON {}",
                    from.to_sql(false),
                    join_keyword(*join_type),
                    to.to_sql(false),
                    on_clause(on_conditions)
                );
                if is_top_level {
                    join
                } else {
                    format!("({join})")
                }
            }
        }
    }
}

/// The words of a join of the type `join_type`, with a space on each side.
fn join_keyword(join_type: i16) -> &'static str {
    match join_type {
        1 => " INNER JOIN ",
        2 => " LEFT JOIN ",
        3 => " RIGHT JOIN ",
        _ => " JOIN ",
    }
}

/// The conditions of a join, in parentheses joined by AND when there are
/// several.
fn on_clause(on_conditions: &[String]) -> String {
    if on_conditions.len() > 1 {
        format!("({})", on_conditions.join(") AND ("))
    } else {
        on_conditions.join(") AND (")
    }
}

fn build_from_tables(rows: &[QueryRow]) -> Vec<String> {
    let mut sources: Vec<TableSource> = rows_by_attr(rows, ATTR_TABLE)
        .into_iter()
        .map(table_source)
        .collect();
    for jrow in rows_by_attr(rows, ATTR_JOIN) {
        let Some((from_table, to_table, on_expr)) = join_parts(jrow) else {
            continue;
        };
        add_join(
            &mut sources,
            from_table,
            to_table,
            on_expr,
            jrow.flag.unwrap_or(1),
        );
    }
    sources.iter().map(|ts| ts.to_sql(true)).collect()
}

/// The source of a table row: the table, in its database when it is in
/// another, with its alias, known by the alias or else by its name.
fn table_source(trow: &QueryRow) -> TableSource {
    let mut expr = String::new();
    if let Some(ref e) = trow.expression {
        expr.push_str(&to_quoted_expr(e));
        expr.push('.');
    }
    if let Some(ref n1) = trow.name1 {
        expr.push_str(&to_optional_quoted(n1, true));
    }
    if let Some(ref n2) = trow.name2 {
        expr.push_str(&to_alias(Some(n2)));
    }
    let key = trow
        .name2
        .as_deref()
        .or(trow.name1.as_deref())
        .unwrap_or("")
        .to_string();
    TableSource::Simple { name: key, expr }
}

/// The two tables and the condition of a join row, or `None` when it lacks
/// one of them.
fn join_parts(jrow: &QueryRow) -> Option<(&str, &str, &str)> {
    Some((
        jrow.name1.as_deref()?,
        jrow.name2.as_deref()?,
        jrow.expression.as_deref()?,
    ))
}

/// Join `from_table` and `to_table` on `on_expr` with the join type `jtype`:
/// in the join that holds both already, or as a new join of their sources.
fn add_join(
    sources: &mut Vec<TableSource>,
    from_table: &str,
    to_table: &str,
    on_expr: &str,
    jtype: i16,
) {
    let (from_idx, to_idx, same_source) = find_join_sources(sources, from_table, to_table);

    if same_source {
        if let Some(idx) = from_idx {
            if !sources[idx].add_join_condition(from_table, to_table, jtype, on_expr) {
                log::warn!(
                    "join condition {on_expr} of {from_table} and {to_table} left out: \
                     the join that holds both is of another type"
                );
            }
            return;
        }
    }

    let (from_ts, to_ts) = take_join_sources(sources, (from_idx, to_idx), from_table, to_table);
    sources.push(TableSource::Join {
        from: Box::new(from_ts),
        to: Box::new(to_ts),
        join_type: jtype,
        on_conditions: vec![on_expr.to_string()],
    });
}

/// The indexes of the first sources that hold `from_table` and `to_table`,
/// and whether that is one source.
fn find_join_sources(
    sources: &[TableSource],
    from_table: &str,
    to_table: &str,
) -> (Option<usize>, Option<usize>, bool) {
    let from_idx = sources.iter().position(|ts| ts.contains_table(from_table));
    let to_idx = sources.iter().position(|ts| ts.contains_table(to_table));
    (from_idx, to_idx, from_idx.is_some() && from_idx == to_idx)
}

/// The sources of the two sides of a join, taken out of `sources` from the
/// indexes found, the higher first, or new for a table no source holds.
fn take_join_sources(
    sources: &mut Vec<TableSource>,
    (from_idx, to_idx): (Option<usize>, Option<usize>),
    from_table: &str,
    to_table: &str,
) -> (TableSource, TableSource) {
    let new = |table: &str| TableSource::Simple {
        name: table.to_string(),
        expr: to_optional_quoted(table, true),
    };
    match (from_idx, to_idx) {
        (Some(fi), Some(ti)) if fi > ti => {
            let from_ts = sources.remove(fi);
            (from_ts, sources.remove(ti))
        }
        (Some(fi), Some(ti)) => {
            let to_ts = sources.remove(ti);
            (sources.remove(fi), to_ts)
        }
        (Some(fi), None) => (sources.remove(fi), new(to_table)),
        (None, Some(ti)) => (new(from_table), sources.remove(ti)),
        (None, None) => (new(from_table), new(to_table)),
    }
}

// ---------------------------------------------------------------------------
// Core SELECT-like SQL generation
// ---------------------------------------------------------------------------

fn append_select_body(
    builder: &mut String,
    rows: &[QueryRow],
    use_prefix: bool,
    into_target: Option<&str>,
    col_filter: &dyn Fn(&QueryRow) -> bool,
    gb_filter: &dyn Fn(&QueryRow) -> bool,
) {
    if use_prefix {
        builder.push_str("SELECT ");
        let sel_type = get_select_type(rows);
        if !sel_type.is_empty() {
            builder.push_str(&sel_type);
            builder.push(' ');
        }
    }

    builder.push_str(&get_select_columns(rows, col_filter));

    if let Some(target) = into_target {
        builder.push_str(" INTO ");
        builder.push_str(&to_optional_quoted(target, true));
    }

    push_clause(builder, "\nFROM ", &build_from_tables(rows).join(", "));
    push_clause(builder, "\nWHERE ", where_expr(rows).unwrap_or(""));
    push_clause(builder, "\nGROUP BY ", &get_groupings(rows, gb_filter));
    push_clause(builder, "\nHAVING ", having_expr(rows).unwrap_or(""));
    push_clause(builder, "\nORDER BY ", &get_orderings(rows));
}

/// Add the clause of `keyword` with `text`, unless `text` is empty.
fn push_clause(builder: &mut String, keyword: &str, text: &str) {
    if !text.is_empty() {
        builder.push_str(keyword);
        builder.push_str(text);
    }
}

/// Whether the Flag of `row` has the bits of `flag`.
fn row_has_flag(row: &QueryRow, flag: i16) -> bool {
    row.flag.is_some_and(|f| (f & flag) != 0)
}

// ---------------------------------------------------------------------------
// Query-type-specific SQL
// ---------------------------------------------------------------------------

fn sql_select(builder: &mut String, rows: &[QueryRow]) {
    append_select_body(builder, rows, true, None, &|_| true, &|_| true);
}

fn sql_delete(builder: &mut String, rows: &[QueryRow]) {
    builder.push_str("DELETE ");
    append_select_body(builder, rows, false, None, &|_| true, &|_| true);
}

fn sql_update(builder: &mut String, rows: &[QueryRow]) {
    builder.push_str("UPDATE ");
    let from = build_from_tables(rows);
    builder.push_str(&from.join(", "));

    let column_rows = rows_by_attr(rows, ATTR_COLUMN);
    let set_parts: Vec<String> = column_rows
        .iter()
        .filter_map(|r| {
            let name2 = r.name2.as_deref()?;
            let expr = r.expression.as_deref()?;
            Some(format!("{} = {}", to_optional_quoted(name2, true), expr))
        })
        .collect();
    if !set_parts.is_empty() {
        builder.push_str("\nSET ");
        builder.push_str(&set_parts.join(", "));
    }

    if let Some(w) = where_expr(rows) {
        builder.push_str("\nWHERE ");
        builder.push_str(w);
    }
}

fn sql_append(builder: &mut String, rows: &[QueryRow]) {
    let target = type_row(rows)
        .and_then(|r| r.name1.as_deref())
        .unwrap_or("");

    builder.push_str("INSERT INTO ");
    builder.push_str(&to_optional_quoted(target, true));

    let all_col_rows = rows_by_attr(rows, ATTR_COLUMN);
    let target_cols = append_target_columns(&all_col_rows);
    if !target_cols.is_empty() {
        builder.push_str(" (");
        builder.push_str(&target_cols.join(", "));
        builder.push(')');
    }

    // Check for VALUES (rows with APPEND_VALUE_FLAG)
    let value_rows: Vec<&&QueryRow> = all_col_rows
        .iter()
        .filter(|r| row_has_flag(r, APPEND_VALUE_FLAG))
        .collect();

    builder.push('\n');
    if !value_rows.is_empty() {
        let values: Vec<&str> = value_rows
            .iter()
            .filter_map(|r| r.expression.as_deref())
            .collect();
        builder.push_str("VALUES (");
        builder.push_str(&values.join(", "));
        builder.push(')');
    } else {
        // SELECT ... FROM ...
        let not_value = |r: &QueryRow| !row_has_flag(r, APPEND_VALUE_FLAG);
        append_select_body(builder, rows, true, None, &not_value, &|_| true);
    }
}

/// The target columns of an append query: of the column rows with name2 set
/// (that are NOT value rows).
fn append_target_columns(col_rows: &[&QueryRow]) -> Vec<String> {
    col_rows
        .iter()
        .filter(|r| r.name2.is_some())
        .filter_map(|r| Some(to_optional_quoted(r.name2.as_deref()?, true)))
        .collect()
}

fn sql_make_table(builder: &mut String, rows: &[QueryRow]) {
    let target = type_row(rows)
        .and_then(|r| r.name1.as_deref())
        .unwrap_or("");
    append_select_body(builder, rows, true, Some(target), &|_| true, &|_| true);
}

fn sql_crosstab(builder: &mut String, rows: &[QueryRow]) {
    // TRANSFORM expression: column rows without PIVOT or NORMAL flag
    let all_col_rows = rows_by_attr(rows, ATTR_COLUMN);
    let transform_row = all_col_rows.iter().find(|r| {
        let f = r.flag.unwrap_or(0);
        (f & (CROSSTAB_PIVOT_FLAG | CROSSTAB_NORMAL_FLAG)) == 0
    });
    if let Some(trow) = transform_row {
        if let Some(ref expr) = trow.expression {
            builder.push_str("TRANSFORM ");
            builder.push_str(expr);
            builder.push_str(&to_alias(trow.name1.as_deref()));
            builder.push('\n');
        }
    }

    // SELECT body with NORMAL columns and NORMAL groupby
    let normal = |r: &QueryRow| row_has_flag(r, CROSSTAB_NORMAL_FLAG);
    append_select_body(builder, rows, true, None, &normal, &normal);

    // PIVOT expression: column row with PIVOT flag
    let pivot_row = all_col_rows
        .iter()
        .find(|r| row_has_flag(r, CROSSTAB_PIVOT_FLAG));
    if let Some(prow) = pivot_row {
        if let Some(ref expr) = prow.expression {
            builder.push_str("\nPIVOT ");
            builder.push_str(expr);
        }
    }
}

fn sql_union(builder: &mut String, rows: &[QueryRow]) {
    let table_rows = rows_by_attr(rows, ATTR_TABLE);

    let part1 = table_rows
        .iter()
        .find(|r| r.name2.as_deref() == Some(UNION_PART1))
        .and_then(|r| r.expression.as_deref());
    let part2 = table_rows
        .iter()
        .find(|r| r.name2.as_deref() == Some(UNION_PART2))
        .and_then(|r| r.expression.as_deref());

    if let Some(p1) = part1 {
        let cleaned = clean_union_string(p1);
        builder.push_str(&cleaned);
    }

    builder.push_str("\nUNION ");

    // UNION_FLAG set means regular UNION; unset means UNION ALL
    if !has_flag(rows, UNION_FLAG) {
        builder.push_str("ALL ");
    }

    if let Some(p2) = part2 {
        let cleaned = clean_union_string(p2);
        builder.push_str(&cleaned);
    }

    let ord = get_orderings(rows);
    if !ord.is_empty() {
        builder.push_str("\nORDER BY ");
        builder.push_str(&ord);
    }
}

fn clean_union_string(s: &str) -> String {
    let trimmed = s.trim();
    let mut result = String::with_capacity(trimmed.len());
    let mut prev_newline = false;
    for c in trimmed.chars() {
        if c == '\r' || c == '\n' {
            if !prev_newline {
                result.push('\n');
                prev_newline = true;
            }
            // 連続する改行は無視（圧縮）
        } else {
            result.push(c);
            prev_newline = false;
        }
    }
    result
}

fn sql_passthrough(builder: &mut String, rows: &[QueryRow]) {
    if let Some(expr) = type_row(rows).and_then(|r| r.expression.as_deref()) {
        builder.push_str(expr);
    }
}

fn sql_ddl(builder: &mut String, rows: &[QueryRow]) {
    if let Some(expr) = type_row(rows).and_then(|r| r.expression.as_deref()) {
        builder.push_str(expr);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Unit tests --

    #[test]
    fn query_type_from_flag() {
        assert_eq!(QueryType::from_flag(1), Some(QueryType::Select));
        assert_eq!(QueryType::from_flag(2), Some(QueryType::MakeTable));
        assert_eq!(QueryType::from_flag(3), Some(QueryType::Append));
        assert_eq!(QueryType::from_flag(4), Some(QueryType::Update));
        assert_eq!(QueryType::from_flag(5), Some(QueryType::Delete));
        assert_eq!(QueryType::from_flag(6), Some(QueryType::Crosstab));
        assert_eq!(QueryType::from_flag(7), Some(QueryType::Ddl));
        assert_eq!(QueryType::from_flag(8), Some(QueryType::Passthrough));
        assert_eq!(QueryType::from_flag(9), Some(QueryType::Union));
        assert_eq!(QueryType::from_flag(0), None);
        assert_eq!(QueryType::from_flag(99), None);
    }

    #[test]
    fn query_type_all() {
        assert_all_variants!(
            QueryType: Select,
            MakeTable,
            Append,
            Update,
            Delete,
            Crosstab,
            Ddl,
            Passthrough,
            Union,
        );
    }

    #[test]
    fn join_type_str() {
        // INNER JOIN
        let ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 1,
            on_conditions: vec!["T1.id = T2.id".to_string()],
        };
        assert_eq!(ts.to_sql(true), "T1 INNER JOIN T2 ON T1.id = T2.id");

        // LEFT JOIN
        let ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 2,
            on_conditions: vec!["T1.id = T2.id".to_string()],
        };
        assert_eq!(ts.to_sql(true), "T1 LEFT JOIN T2 ON T1.id = T2.id");

        // RIGHT JOIN
        let ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 3,
            on_conditions: vec!["T1.id = T2.id".to_string()],
        };
        assert_eq!(ts.to_sql(true), "T1 RIGHT JOIN T2 ON T1.id = T2.id");
    }

    #[test]
    fn join_multi_on() {
        let ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 1,
            on_conditions: vec!["T1.a = T2.a".to_string(), "T1.b = T2.b".to_string()],
        };
        assert_eq!(
            ts.to_sql(true),
            "T1 INNER JOIN T2 ON (T1.a = T2.a) AND (T1.b = T2.b)"
        );
    }

    #[test]
    fn join_nested_parens() {
        let inner = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 1,
            on_conditions: vec!["T1.id = T2.id".to_string()],
        };
        let outer = TableSource::Join {
            from: Box::new(inner),
            to: Box::new(TableSource::Simple {
                name: "T3".to_string(),
                expr: "T3".to_string(),
            }),
            join_type: 2,
            on_conditions: vec!["T1.id = T3.id".to_string()],
        };
        assert_eq!(
            outer.to_sql(true),
            "(T1 INNER JOIN T2 ON T1.id = T2.id) LEFT JOIN T3 ON T1.id = T3.id"
        );
    }

    #[test]
    fn quoting_simple() {
        assert_eq!(to_optional_quoted("Table1", true), "Table1");
        assert_eq!(to_optional_quoted("col1", true), "col1");
    }

    #[test]
    fn quoting_with_space() {
        assert_eq!(
            to_optional_quoted("Another Table", false),
            "[Another Table]"
        );
    }

    #[test]
    fn quoting_dotted_identifier() {
        assert_eq!(to_optional_quoted("Table1.col1", true), "Table1.col1");
    }

    #[test]
    fn quoting_already_quoted() {
        assert_eq!(to_optional_quoted("[Table1]", true), "[Table1]");
    }

    #[test]
    fn quoting_bracket_escape() {
        assert_eq!(to_quoted_expr("col]x"), "[col]]x]");
    }

    // -- Integration tests with real .mdb files --

    fn test_data_path(relative: &str) -> Option<std::path::PathBuf> {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let path = std::path::PathBuf::from(manifest_dir)
            .join("../../testdata")
            .join(relative);
        if path.exists() {
            Some(path)
        } else {
            None
        }
    }

    macro_rules! skip_if_missing {
        ($path:expr) => {
            match test_data_path($path) {
                Some(p) => p,
                None => {
                    eprintln!("SKIP: test data not found: {}", $path);
                    return;
                }
            }
        };
    }

    #[test]
    fn read_queries_in_a_catalog_already_read() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let catalog = read_catalog(&mut reader).unwrap();
        let read = read_queries(&mut reader).unwrap();
        assert_eq!(read.len(), 9);
        assert_eq!(
            format!("{:?}", read_queries_in(&mut reader, &catalog).unwrap()),
            format!("{read:?}")
        );
    }

    #[test]
    fn read_queries_count() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert_eq!(queries.len(), 9, "should have 9 queries");
    }

    /// queryTestV2003.mdb with one row of MSysQueries made unreadable:
    /// the row offset at 123108 gets the offset of the row before it,
    /// which leaves the row no bytes.
    fn query_test_with_an_unreadable_row() -> Option<Vec<u8>> {
        let path = test_data_path("V2003/queryTestV2003.mdb")?;
        let mut bytes = std::fs::read(path).ok()?;
        bytes.copy_within(123106..123108, 123108);
        Some(bytes)
    }

    #[test]
    fn read_queries_incomplete_when_a_row_cannot_be_read() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert!(queries.iter().all(|q| !q.incomplete));

        let bytes = query_test_with_an_unreadable_row().unwrap();
        let mut reader =
            PageReader::open_reader_with_password(std::io::Cursor::new(bytes), None).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        // The names and types are still there, but any definition may
        // have lost the row; DeleteQuery lost its WHERE clause.
        assert_eq!(queries.len(), 9);
        assert!(queries.iter().all(|q| q.incomplete));
        let delete = queries.iter().find(|q| q.name == "DeleteQuery").unwrap();
        assert!(!query_to_sql(delete).contains("WHERE"));
    }

    #[test]
    fn read_queries_names() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let names: Vec<&str> = queries.iter().map(|q| q.name.as_str()).collect();
        assert!(names.contains(&"SelectQuery"));
        assert!(names.contains(&"DeleteQuery"));
        assert!(names.contains(&"UpdateQuery"));
        assert!(names.contains(&"AppendQuery"));
        assert!(names.contains(&"MakeTableQuery"));
        assert!(names.contains(&"CrosstabQuery"));
        assert!(names.contains(&"UnionQuery"));
        assert!(names.contains(&"PassthroughQuery"));
        assert!(names.contains(&"DataDefinitionQuery"));
    }

    /// The queries of the queryTest databases, and the type of each.
    const QUERY_TEST_TYPES: [(&str, QueryType); 9] = [
        ("SelectQuery", QueryType::Select),
        ("DeleteQuery", QueryType::Delete),
        ("UpdateQuery", QueryType::Update),
        ("AppendQuery", QueryType::Append),
        ("MakeTableQuery", QueryType::MakeTable),
        ("CrosstabQuery", QueryType::Crosstab),
        ("UnionQuery", QueryType::Union),
        ("PassthroughQuery", QueryType::Passthrough),
        ("DataDefinitionQuery", QueryType::Ddl),
    ];

    /// Checks that each of `queries` is of the type QUERY_TEST_TYPES gives it.
    fn assert_query_types(queries: &[QueryDef]) {
        for q in queries {
            let (_, expected) = QUERY_TEST_TYPES
                .iter()
                .find(|(name, _)| *name == q.name)
                .unwrap_or_else(|| panic!("unexpected query name: {}", q.name));
            assert_eq!(q.query_type, *expected, "type mismatch for {}", q.name);
        }
    }

    #[test]
    fn read_queries_types() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert_query_types(&queries);
    }

    fn find_query<'a>(queries: &'a [QueryDef], name: &str) -> &'a QueryDef {
        queries.iter().find(|q| q.name == name).unwrap()
    }

    /// Queries of Sports.accdb that join two tables by conditions after both
    /// are inside one join, with the FROM clause of the SQL view of Access,
    /// which puts the conditions on the innermost join that holds both,
    /// whatever the type of the joins around it.
    const INNERMOST_JOINS: [(&str, &str); 4] = [
        (
            "Statistics-Age Champion",
            "FROM House RIGHT JOIN (EventType RIGHT JOIN (((([Sex Sub] RIGHT JOIN Events \
             ON [Sex Sub].Sex = Events.Sex) INNER JOIN (CompetitorEventAge INNER JOIN \
             Competitors ON CompetitorEventAge.Cage = Competitors.Age) ON Events.Age = \
             CompetitorEventAge.Eage) INNER JOIN CompEvents ON Competitors.PIN = \
             CompEvents.PIN) INNER JOIN Heats ON (Heats.Heat = CompEvents.Heat) AND \
             (Heats.F_Lev = CompEvents.F_Lev) AND (Heats.E_Code = CompEvents.E_Code) AND \
             (Events.E_Code = Heats.E_Code)) ON EventType.ET_Code = Events.ET_Code) ON \
             House.H_Code = Competitors.H_Code",
        ),
        (
            "All Points",
            "FROM EventType INNER JOIN ((Events INNER JOIN CompEvents ON Events.E_Code = \
             CompEvents.E_Code) INNER JOIN Heats ON (Heats.Heat = CompEvents.Heat) AND \
             (Heats.F_Lev = CompEvents.F_Lev) AND (Heats.E_Code = CompEvents.E_Code) AND \
             (Events.E_Code = Heats.E_Code)) ON EventType.ET_Code = Events.ET_Code",
        ),
        (
            "CompetitorsSubform2",
            "FROM EventType INNER JOIN (Competitors INNER JOIN ((CompEvents INNER JOIN \
             Events ON CompEvents.E_Code = Events.E_Code) INNER JOIN (Heats INNER JOIN \
             PointsScale ON Heats.PtScale = PointsScale.PtScale) ON (Heats.Heat = \
             CompEvents.Heat) AND (Heats.E_Code = CompEvents.E_Code) AND \
             (CompEvents.Place = PointsScale.Place)) ON Competitors.PIN = \
             CompEvents.PIN) ON EventType.ET_Code = Events.ET_Code",
        ),
        (
            "Stats_%_Pts",
            "FROM House INNER JOIN (Competitors INNER JOIN (CompEvents INNER JOIN (Heats \
             INNER JOIN PointsScale ON Heats.PtScale = PointsScale.PtScale) ON \
             (Heats.Heat = CompEvents.Heat) AND (Heats.E_Code = CompEvents.E_Code) AND \
             (CompEvents.Place = PointsScale.Place)) ON Competitors.PIN = \
             CompEvents.PIN) ON House.H_Code = Competitors.H_Code",
        ),
    ];

    #[test]
    fn join_conditions_go_to_the_innermost_join_of_both_tables() {
        let path = skip_if_missing!("saveastext/SportsAdmin/Sports.accdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        for (name, expected) in INNERMOST_JOINS {
            let sql = query_to_sql(find_query(&queries, name));
            let from = sql.lines().find(|l| l.starts_with("FROM ")).unwrap();
            assert_eq!(from.trim_end_matches(';'), expected, "{name}");
        }
    }

    #[test]
    fn sql_delete_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "DeleteQuery");
        let sql = query_to_sql(q);
        // Expected:
        // DELETE Table1.col1, Table1.col2, Table1.col3
        // FROM Table1
        // WHERE (((Table1.col1)>"blah"));
        assert!(
            sql.starts_with("DELETE "),
            "should start with DELETE: {sql}"
        );
        assert!(
            sql.contains("Table1.col1"),
            "should contain Table1.col1: {sql}"
        );
        assert!(
            sql.contains("FROM Table1"),
            "should contain FROM Table1: {sql}"
        );
        assert!(
            sql.contains("WHERE (((Table1.col1)>\"blah\"))"),
            "should contain WHERE clause: {sql}"
        );
        assert!(sql.ends_with(';'), "should end with semicolon: {sql}");
    }

    #[test]
    fn sql_select_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "SelectQuery");
        let sql = query_to_sql(q);
        assert!(
            sql.starts_with("SELECT DISTINCT "),
            "should start with SELECT DISTINCT: {sql}"
        );
        assert!(sql.contains("Table1.*"), "should contain Table1.*: {sql}");
        assert!(
            sql.contains("Table2.col1"),
            "should contain Table2.col1: {sql}"
        );
        assert!(
            sql.contains("LEFT JOIN Table3 ON Table1.col1 = Table3.col1"),
            "should contain LEFT JOIN: {sql}"
        );
        assert!(
            sql.contains("INNER JOIN Table2"),
            "should contain INNER JOIN: {sql}"
        );
        assert!(
            sql.contains("ORDER BY Table2.col1"),
            "should contain ORDER BY: {sql}"
        );
    }

    #[test]
    fn sql_append_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "AppendQuery");
        let sql = query_to_sql(q);
        assert!(
            sql.starts_with("INSERT INTO Table3"),
            "should start with INSERT INTO Table3: {sql}"
        );
        assert!(
            sql.contains("(col2, col2, col3)"),
            "should contain target columns: {sql}"
        );
        assert!(sql.contains("SELECT "), "should contain SELECT: {sql}");
        assert!(
            sql.contains("INNER JOIN Table2 ON [Table1].[col1]=[Table2].[col1]"),
            "should contain JOIN: {sql}"
        );
    }

    #[test]
    fn sql_update_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "UpdateQuery");
        let sql = query_to_sql(q);
        assert!(
            sql.contains("PARAMETERS [User Name] Text;"),
            "should contain PARAMETERS: {sql}"
        );
        assert!(
            sql.contains("UPDATE Table1"),
            "should contain UPDATE Table1: {sql}"
        );
        assert!(sql.contains("SET "), "should contain SET: {sql}");
        assert!(
            sql.contains("Table1.col1 = \"foo\""),
            "should contain col1 assignment: {sql}"
        );
    }

    #[test]
    fn sql_make_table_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "MakeTableQuery");
        let sql = query_to_sql(q);
        assert!(
            sql.contains("INTO Table4"),
            "should contain INTO Table4: {sql}"
        );
        assert!(sql.contains("SELECT "), "should contain SELECT: {sql}");
        assert!(
            sql.contains("Max(Table2.col1) AS MaxOfcol1"),
            "should contain aggregate: {sql}"
        );
        assert!(
            sql.contains("GROUP BY Table2.col2, Table3.col2"),
            "should contain GROUP BY: {sql}"
        );
    }

    #[test]
    fn sql_crosstab_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "CrosstabQuery");
        let sql = query_to_sql(q);
        assert!(
            sql.starts_with("TRANSFORM "),
            "should start with TRANSFORM: {sql}"
        );
        assert!(
            sql.contains("Count([Table2].[col2]) AS CountOfcol2"),
            "should contain TRANSFORM expression: {sql}"
        );
        assert!(
            sql.contains("PIVOT [Table1].[col1]"),
            "should contain PIVOT: {sql}"
        );
    }

    #[test]
    fn no_queries_returns_empty() {
        let path = skip_if_missing!("V2003/testV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert!(queries.is_empty(), "testV2003.mdb should have no queries");
    }

    // -- resolve_query_columns tests ------------------------------------------

    fn make_col(name: &str) -> table::ColumnDef {
        table::ColumnDef {
            name: name.to_string(),
            col_type: crate::format::ColumnType::Long,
            col_num: 0,
            var_col_num: 0,
            fixed_offset: 0,
            col_size: 4,
            flags: 0,
            is_fixed: true,
            precision: 0,
            scale: 0,
            is_calculated: false,
            display_index: 0,
            complex_id: None,
        }
    }

    #[test]
    fn resolve_all_columns_present() {
        let columns = vec![
            make_col("ObjectId"),
            make_col("Attribute"),
            make_col("Order"),
            make_col("Name1"),
            make_col("Name2"),
            make_col("Expression"),
            make_col("Flag"),
            make_col("LvExtra"),
        ];
        let ci = resolve_query_columns(&columns).unwrap();
        assert_eq!(ci.object_id, 0);
        assert_eq!(ci.attribute, 1);
        assert_eq!(ci.order, Some(2));
        assert_eq!(ci.name1, Some(3));
        assert_eq!(ci.name2, Some(4));
        assert_eq!(ci.expression, Some(5));
        assert_eq!(ci.flag, Some(6));
        assert_eq!(ci.extra, Some(7));
    }

    #[test]
    fn resolve_missing_object_id() {
        let columns = vec![make_col("Attribute")];
        assert!(resolve_query_columns(&columns).is_err());
    }

    #[test]
    fn resolve_missing_attribute() {
        let columns = vec![make_col("ObjectId")];
        assert!(resolve_query_columns(&columns).is_err());
    }

    #[test]
    fn resolve_optional_columns_missing() {
        let columns = vec![make_col("ObjectId"), make_col("Attribute")];
        let ci = resolve_query_columns(&columns).unwrap();
        assert_eq!(ci.object_id, 0);
        assert_eq!(ci.attribute, 1);
        assert_eq!(ci.order, None);
        assert_eq!(ci.name1, None);
        assert_eq!(ci.expression, None);
    }

    #[test]
    fn resolve_unknown_column_ignored() {
        let columns = vec![
            make_col("ObjectId"),
            make_col("Attribute"),
            make_col("UnknownCol"),
        ];
        let ci = resolve_query_columns(&columns).unwrap();
        assert_eq!(ci.object_id, 0);
        assert_eq!(ci.attribute, 1);
        assert_eq!(ci.order, None);
    }

    // -- param_type_name all flag values -------------------------------------

    #[test]
    fn param_type_name_all_flags() {
        assert_eq!(param_type_name(0), Some("Value"));
        assert_eq!(param_type_name(1), Some("Bit"));
        assert_eq!(param_type_name(2), Some("Byte"));
        assert_eq!(param_type_name(3), Some("Short"));
        assert_eq!(param_type_name(4), Some("Long"));
        assert_eq!(param_type_name(5), Some("Currency"));
        assert_eq!(param_type_name(6), Some("IEEESingle"));
        assert_eq!(param_type_name(7), Some("IEEEDouble"));
        assert_eq!(param_type_name(8), Some("DateTime"));
        assert_eq!(param_type_name(9), Some("Binary"));
        assert_eq!(param_type_name(10), Some("Text"));
        assert_eq!(param_type_name(11), Some("LongBinary"));
        assert_eq!(param_type_name(15), Some("Guid"));
        assert_eq!(param_type_name(-1), None);
        assert_eq!(param_type_name(99), None);
        assert_eq!(param_type_name(12), None);
        assert_eq!(param_type_name(13), None);
        assert_eq!(param_type_name(14), None);
    }

    // -- clean_union_string --------------------------------------------------

    #[test]
    fn clean_union_string_basic() {
        let result = clean_union_string("  SELECT * FROM T1  ");
        assert_eq!(result, "SELECT * FROM T1");
    }

    #[test]
    fn clean_union_string_collapses_newlines() {
        let input = "SELECT *\n\n\nFROM T1\r\n\r\nWHERE 1=1";
        let result = clean_union_string(input);
        assert_eq!(result, "SELECT *\nFROM T1\nWHERE 1=1");
    }

    #[test]
    fn clean_union_string_cr_only() {
        let result = clean_union_string("A\r\r\rB");
        assert_eq!(result, "A\nB");
    }

    // -- get_byte / get_binary fallback paths ---------------------------------

    #[test]
    fn get_byte_wrong_type() {
        let row = vec![Value::Long(42)];
        assert_eq!(get_byte(&row, 0), None);
    }

    #[test]
    fn get_binary_wrong_type() {
        let row = vec![Value::Long(42)];
        assert_eq!(get_binary(&row, 0), None);
    }

    #[test]
    fn get_text_empty_string() {
        let row = vec![Value::Text(String::new())];
        assert_eq!(get_text(&row, 0), None);
    }

    #[test]
    fn get_int_wrong_type() {
        let row = vec![Value::Long(42)];
        assert_eq!(get_int(&row, 0), None);
    }

    #[test]
    fn get_long_wrong_type() {
        let row = vec![Value::Text("hello".into())];
        assert_eq!(get_long(&row, 0), None);
    }

    // -- get_select_type tests ------------------------------------------------

    #[test]
    fn get_select_type_distinct_row() {
        let rows = vec![QueryRow {
            attribute: ATTR_FLAG,
            expression: None,
            name1: None,
            name2: None,
            flag: Some(DISTINCT_ROW),
            extra: None,
        }];
        assert_eq!(get_select_type(&rows), "DISTINCTROW");
    }

    #[test]
    fn get_select_type_top() {
        let rows = vec![QueryRow {
            attribute: ATTR_FLAG,
            expression: None,
            name1: Some("10".to_string()),
            name2: None,
            flag: Some(TOP),
            extra: None,
        }];
        assert_eq!(get_select_type(&rows), "TOP 10");
    }

    #[test]
    fn get_select_type_top_percent() {
        let rows = vec![QueryRow {
            attribute: ATTR_FLAG,
            expression: None,
            name1: Some("25".to_string()),
            name2: None,
            flag: Some(TOP | PERCENT),
            extra: None,
        }];
        assert_eq!(get_select_type(&rows), "TOP 25 PERCENT");
    }

    #[test]
    fn get_select_type_none() {
        let rows = vec![QueryRow {
            attribute: ATTR_FLAG,
            expression: None,
            name1: None,
            name2: None,
            flag: Some(0),
            extra: None,
        }];
        assert_eq!(get_select_type(&rows), "");
    }

    // -- format_parameters tests ----------------------------------------------

    #[test]
    fn reserved_words_are_sorted() {
        assert!(RESERVED_WORDS.is_sorted());
    }

    #[test]
    fn parameter_names_are_quoted_where_access_needs_it() {
        // Each name as stored, and as jetdb writes it, which Access takes.
        for (stored, shown) in [
            ("pid", "pid"),
            ("User_Name", "User_Name"),
            ("User Name", "[User Name]"),
            ("What Now?", "[What Now?]"),
            ("[User Name]", "[User Name]"),
            ("[pid]", "[pid]"),
            ("Forms!G!d", "Forms!G!d"),
            ("Fo!Ma n!x", "Fo![Ma n]!x"),
            ("[F o]!A b", "[F o]![A b]"),
            (
                "[Forms]![Main Form]![txt Id]",
                "[Forms]![Main Form]![txt Id]",
            ),
            ("[a.b]", "[a.b]"),
            ("[a!b]", "[a!b]"),
            ("Enter value!", "[Enter value!]"),
            ("Enter!", "[Enter!]"),
            ("a!b!", "[a!b!]"),
            ("a..b", "[a..b]"),
            ("SELECT", "[SELECT]"),
            ("Date", "[Date]"),
            ("[Date]", "[Date]"),
            ("DateFrom", "DateFrom"),
            ("Forms!G!Date", "Forms!G!Date"),
        ] {
            assert_eq!(to_quoted_parameter(stored), shown, "{stored}");
        }
    }

    #[test]
    fn escaped_brackets_do_not_end_a_parameter_part() {
        for (stored, shown) in [
            ("[a]]b.c]", "[a]]b.c]"),
            ("[a]]b!c]", "[a]]b!c]"),
            ("[a]]].b c", "[a]]].[b c]"),
            ("[a]]]!b c", "[a]]]![b c]"),
        ] {
            assert_eq!(to_quoted_parameter(stored), shown, "{stored}");
        }
    }

    #[test]
    fn format_parameters_text_with_size() {
        let rows = vec![QueryRow {
            attribute: ATTR_PARAMETER,
            expression: None,
            name1: Some("Param1".to_string()),
            name2: None,
            flag: Some(10), // Text
            extra: Some(255),
        }];
        let result = format_parameters(&rows);
        assert_eq!(result, "Param1 Text(255)");
    }

    #[test]
    fn format_parameters_text_no_size() {
        let rows = vec![QueryRow {
            attribute: ATTR_PARAMETER,
            expression: None,
            name1: Some("Param1".to_string()),
            name2: None,
            flag: Some(10), // Text
            extra: Some(0), // zero size → not appended
        }];
        let result = format_parameters(&rows);
        assert_eq!(result, "Param1 Text");
    }

    #[test]
    fn format_parameters_multiple() {
        let rows = vec![
            QueryRow {
                attribute: ATTR_PARAMETER,
                expression: None,
                name1: Some("P1".to_string()),
                name2: None,
                flag: Some(4), // Long
                extra: None,
            },
            QueryRow {
                attribute: ATTR_PARAMETER,
                expression: None,
                name1: Some("P2".to_string()),
                name2: None,
                flag: Some(8), // DateTime
                extra: None,
            },
        ];
        let result = format_parameters(&rows);
        assert_eq!(result, "P1 Long, P2 DateTime");
    }

    // -- get_orderings DESC test -----------------------------------------------

    #[test]
    fn get_orderings_desc() {
        let rows = vec![QueryRow {
            attribute: ATTR_ORDERBY,
            expression: Some("Table1.col1".to_string()),
            name1: Some("D".to_string()),
            name2: None,
            flag: None,
            extra: None,
        }];
        assert_eq!(get_orderings(&rows), "Table1.col1 DESC");
    }

    #[test]
    fn get_orderings_asc() {
        let rows = vec![QueryRow {
            attribute: ATTR_ORDERBY,
            expression: Some("Table1.col1".to_string()),
            name1: None,
            name2: None,
            flag: None,
            extra: None,
        }];
        assert_eq!(get_orderings(&rows), "Table1.col1");
    }

    // -- same_join tests -------------------------------------------------------

    #[test]
    fn same_join_matching_type() {
        let mut ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 1,
            on_conditions: vec!["T1.a = T2.a".to_string()],
        };
        assert!(ts.same_join(1, "T1.b = T2.b"));
        // New condition should be inserted at front
        if let TableSource::Join { on_conditions, .. } = &ts {
            assert_eq!(on_conditions[0], "T1.b = T2.b");
            assert_eq!(on_conditions[1], "T1.a = T2.a");
        }
    }

    #[test]
    fn same_join_different_type() {
        let mut ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 1,
            on_conditions: vec!["T1.a = T2.a".to_string()],
        };
        assert!(!ts.same_join(2, "T1.b = T2.b")); // different join type
    }

    #[test]
    fn same_join_on_simple() {
        let mut ts = TableSource::Simple {
            name: "T1".to_string(),
            expr: "T1".to_string(),
        };
        assert!(!ts.same_join(1, "T1.a = T2.a")); // Simple → always false
    }

    // -- unknown JOIN type ---------------------------------------------------

    #[test]
    fn join_unknown_type() {
        let ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 99,
            on_conditions: vec!["T1.id = T2.id".to_string()],
        };
        assert_eq!(ts.to_sql(true), "T1 JOIN T2 ON T1.id = T2.id");
    }

    // -- sql_append VALUES branch ---------------------------------------------

    #[test]
    fn sql_append_values() {
        let rows = vec![
            QueryRow {
                attribute: ATTR_TYPE,
                expression: None,
                name1: Some("TargetTable".to_string()),
                name2: None,
                flag: Some(3), // Append
                extra: None,
            },
            QueryRow {
                attribute: ATTR_COLUMN,
                expression: Some("42".to_string()),
                name1: None,
                name2: Some("col1".to_string()),
                flag: Some(APPEND_VALUE_FLAG),
                extra: None,
            },
            QueryRow {
                attribute: ATTR_COLUMN,
                expression: Some("'hello'".to_string()),
                name1: None,
                name2: Some("col2".to_string()),
                flag: Some(APPEND_VALUE_FLAG),
                extra: None,
            },
        ];
        let mut builder = String::new();
        sql_append(&mut builder, &rows);
        assert!(builder.contains("INSERT INTO TargetTable"));
        assert!(builder.contains("(col1, col2)"));
        assert!(builder.contains("VALUES (42, 'hello')"));
    }

    // -- query_to_sql OWNER_ACCESS -------------------------------------------

    #[test]
    fn query_to_sql_owner_access() {
        let qdef = QueryDef {
            name: "TestQuery".to_string(),
            query_type: QueryType::Select,
            incomplete: false,
            rows: vec![
                QueryRow {
                    attribute: ATTR_TYPE,
                    expression: None,
                    name1: None,
                    name2: None,
                    flag: Some(1),
                    extra: None,
                },
                QueryRow {
                    attribute: ATTR_FLAG,
                    expression: None,
                    name1: None,
                    name2: None,
                    flag: Some(SELECT_STAR | OWNER_ACCESS),
                    extra: None,
                },
                QueryRow {
                    attribute: ATTR_TABLE,
                    expression: None,
                    name1: Some("Table1".to_string()),
                    name2: None,
                    flag: None,
                    extra: None,
                },
            ],
        };
        let sql = query_to_sql(&qdef);
        assert!(
            sql.contains("WITH OWNERACCESS OPTION"),
            "should contain OWNER_ACCESS: {sql}"
        );
        assert!(sql.contains("*"), "should contain SELECT *: {sql}");
    }

    // -- sql_union integration test ------------------------------------------

    #[test]
    fn sql_union_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "UnionQuery");
        let sql = query_to_sql(q);
        assert!(sql.contains("UNION"), "should contain UNION: {sql}");
    }

    // -- sql_passthrough integration test ------------------------------------

    #[test]
    fn sql_passthrough_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "PassthroughQuery");
        let sql = query_to_sql(q);
        // Passthrough queries don't have semicolons added by query_to_sql
        assert!(!sql.is_empty(), "passthrough query should produce SQL");
    }

    // -- sql_ddl integration test --------------------------------------------

    #[test]
    fn sql_ddl_query() {
        let path = skip_if_missing!("V2003/queryTestV2003.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        let q = find_query(&queries, "DataDefinitionQuery");
        let sql = query_to_sql(q);
        assert!(!sql.is_empty(), "DDL query should produce SQL");
    }

    // -- build_from_tables with external DB ref and alias ----------------------

    #[test]
    fn build_from_tables_with_alias() {
        let rows = vec![QueryRow {
            attribute: ATTR_TABLE,
            expression: None,
            name1: Some("Table1".to_string()),
            name2: Some("T1".to_string()),
            flag: None,
            extra: None,
        }];
        let result = build_from_tables(&rows);
        assert_eq!(result, vec!["Table1 AS T1"]);
    }

    #[test]
    fn build_from_tables_with_external_db() {
        let rows = vec![QueryRow {
            attribute: ATTR_TABLE,
            expression: Some("C:\\path\\to\\db.mdb".to_string()),
            name1: Some("Table1".to_string()),
            name2: None,
            flag: None,
            extra: None,
        }];
        let result = build_from_tables(&rows);
        assert_eq!(result.len(), 1);
        assert!(result[0].contains("[C:\\path\\to\\db.mdb]"));
        assert!(result[0].contains("Table1"));
    }

    #[test]
    fn build_from_tables_join_missing_name() {
        // JOIN row with missing name1/name2 should be skipped
        let rows = vec![
            QueryRow {
                attribute: ATTR_TABLE,
                expression: None,
                name1: Some("T1".to_string()),
                name2: None,
                flag: None,
                extra: None,
            },
            QueryRow {
                attribute: ATTR_JOIN,
                expression: Some("T1.id = T2.id".to_string()),
                name1: None, // missing from_table
                name2: Some("T2".to_string()),
                flag: Some(1),
                extra: None,
            },
        ];
        let result = build_from_tables(&rows);
        // JOIN is skipped due to missing name1, only T1 remains
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], "T1");
    }

    #[test]
    fn build_from_tables_join_both_not_found() {
        // JOIN where neither table is in existing sources
        let rows = vec![QueryRow {
            attribute: ATTR_JOIN,
            expression: Some("A.id = B.id".to_string()),
            name1: Some("A".to_string()),
            name2: Some("B".to_string()),
            flag: Some(1),
            extra: None,
        }];
        let result = build_from_tables(&rows);
        assert_eq!(result.len(), 1);
        assert!(result[0].contains("INNER JOIN"));
    }

    // -- contains_table -------------------------------------------------------

    #[test]
    fn contains_table_simple() {
        let ts = TableSource::Simple {
            name: "Table1".to_string(),
            expr: "Table1".to_string(),
        };
        assert!(ts.contains_table("Table1"));
        assert!(ts.contains_table("table1")); // case insensitive
        assert!(!ts.contains_table("Table2"));
    }

    #[test]
    fn contains_table_nested_join() {
        let ts = TableSource::Join {
            from: Box::new(TableSource::Simple {
                name: "T1".to_string(),
                expr: "T1".to_string(),
            }),
            to: Box::new(TableSource::Simple {
                name: "T2".to_string(),
                expr: "T2".to_string(),
            }),
            join_type: 1,
            on_conditions: vec!["T1.id = T2.id".to_string()],
        };
        assert!(ts.contains_table("T1"));
        assert!(ts.contains_table("T2"));
        assert!(!ts.contains_table("T3"));
    }

    // -- to_alias / quoting edge cases ----------------------------------------

    #[test]
    fn to_alias_none() {
        assert_eq!(to_alias(None), "");
    }

    #[test]
    fn to_alias_some() {
        assert_eq!(to_alias(Some("Alias1")), " AS Alias1");
    }

    #[test]
    fn is_quoted_true() {
        assert!(is_quoted("[Table1]"));
    }

    #[test]
    fn is_quoted_false() {
        assert!(!is_quoted("Table1"));
        assert!(!is_quoted("[T"));
        assert!(!is_quoted("T]"));
        assert!(!is_quoted(""));
    }

    #[test]
    fn needs_quoting_simple() {
        assert!(!needs_quoting("Table1"));
        assert!(needs_quoting("My Table"));
        assert!(needs_quoting("col-1"));
    }

    #[test]
    fn needs_quoting_reserved_words() {
        for word in ["From", "IN", "Percent", "select"] {
            assert!(needs_quoting(word), "{word}");
        }
        for name in ["FromDate", "Selected", "Name", "Count"] {
            assert!(!needs_quoting(name), "{name}");
        }
    }

    #[test]
    fn reserved_aliases_are_quoted() {
        let row =
            |attribute, expression: Option<&str>, name1: &str, name2: Option<&str>| QueryRow {
                attribute,
                expression: expression.map(str::to_string),
                name1: Some(name1.to_string()),
                name2: name2.map(str::to_string),
                flag: None,
                extra: None,
            };
        let rows = vec![
            row(ATTR_COLUMN, Some("[select].a"), "From", None),
            row(ATTR_COLUMN, Some("[select].b"), "[IN]", None),
            row(ATTR_TABLE, None, "T", Some("select")),
            row(ATTR_TABLE, None, "Order", None),
        ];
        let mut sql = String::new();
        sql_select(&mut sql, &rows);
        assert_eq!(
            sql,
            "SELECT [select].a AS [From], [select].b AS [IN]\nFROM T AS [select], [Order]"
        );
    }

    #[test]
    fn reserved_parts_of_identifiers_are_quoted() {
        assert_eq!(to_optional_quoted("Order.Date", true), "[Order].[Date]");
        assert_eq!(to_optional_quoted("T.[Date]", true), "T.[Date]");
    }

    // -- sql_select with no columns and no tables ---------------------------

    #[test]
    fn sql_select_empty() {
        let rows = vec![QueryRow {
            attribute: ATTR_FLAG,
            expression: None,
            name1: None,
            name2: None,
            flag: Some(0),
            extra: None,
        }];
        let mut builder = String::new();
        sql_select(&mut builder, &rows);
        assert!(builder.starts_with("SELECT "));
    }

    #[test]
    fn read_queries_form_prop_test() {
        let path = skip_if_missing!("formPropTest.accdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        // 3 queries in catalog, but ~sq_fF_Table1 is an embedded query (skipped)
        assert_eq!(
            queries.len(),
            2,
            "formPropTest.accdb should have 2 user queries"
        );
        for q in &queries {
            assert!(
                !q.name.starts_with("~sq_"),
                "embedded query should be filtered: {}",
                q.name
            );
            // Both lack ATTR_TYPE, so they default to Select
            assert_eq!(
                q.query_type,
                QueryType::Select,
                "query '{}' should default to Select",
                q.name
            );
        }

        // Verify Japanese query name and SQL content
        let jp_query = queries.iter().find(|q| q.name == "jp_クエリ_02");
        assert!(
            jp_query.is_some(),
            "should contain jp_クエリ_02, found: {:?}",
            queries.iter().map(|q| &q.name).collect::<Vec<_>>()
        );
        let sql = query_to_sql(jp_query.unwrap());
        assert!(
            sql.contains("jp_テーブル2"),
            "jp_クエリ_02 SQL should reference jp_テーブル2, got: {sql}"
        );
    }

    #[test]
    fn read_queries_jet3() {
        let path = skip_if_missing!("V1997/queryTestV1997.mdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert!(
            queries.len() >= 9,
            "queryTestV1997.mdb should have at least 9 queries, got {}",
            queries.len()
        );
        let names: Vec<&str> = queries.iter().map(|q| q.name.as_str()).collect();
        assert!(names.contains(&"SelectQuery"), "should contain SelectQuery");
        assert!(names.contains(&"UnionQuery"), "should contain UnionQuery");
        assert_query_types(&queries);
    }

    #[test]
    fn read_queries_ace14() {
        let path = skip_if_missing!("V2010/queryTestV2010.accdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert!(
            queries.len() >= 9,
            "queryTestV2010.accdb should have at least 9 queries, got {}",
            queries.len()
        );
        let names: Vec<&str> = queries.iter().map(|q| q.name.as_str()).collect();
        assert!(names.contains(&"SelectQuery"), "should contain SelectQuery");
        assert!(names.contains(&"UnionQuery"), "should contain UnionQuery");
        assert_query_types(&queries);
    }

    #[test]
    fn read_queries_v2007() {
        let path = skip_if_missing!("V2007/queryTestV2007.accdb");
        let mut reader = PageReader::open(&path).unwrap();
        let queries = read_queries(&mut reader).unwrap();
        assert!(
            queries.len() >= 9,
            "queryTestV2007.accdb should have at least 9 queries, got {}",
            queries.len()
        );
        assert_query_types(&queries);
    }
}
