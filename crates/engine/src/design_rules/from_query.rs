//! Translate object-query text into the structured scope a rule stores. The query is only an
//! input form: rules keep identities, and one resolver evaluates them whatever their origin.
//! Text a scope cannot express exactly is refused, never widened or narrowed.
use super::{MAX_SCOPE_IDS, ObjectKind, Project, Scope, Uuid, Value, json};
use crate::{
    board::{query as board_query, via_nets::persistent_net_ids},
    query::{self, Comparison, Expression, ExpressionKind, Predicate, TextField},
};
use serde::Deserialize;
use std::{collections::BTreeSet, fmt};

/// Why query text has no equivalent rule scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScopeRefusalKind {
    /// The text is not a valid object query.
    Syntax(query::ParseErrorKind),
    /// The addressed board is not in this project.
    UnknownBoard,
    /// No object of this project has the name.
    UnknownValue,
    /// Several identities share the name.
    AmbiguousValue,
    /// The query is valid, but a rule scope cannot express it.
    Unsupported,
}

/// A refused translation. `offset` is a zero-based UTF-8 byte position in the query text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeRefusal {
    pub kind: ScopeRefusalKind,
    pub offset: usize,
    pub message: String,
}

impl fmt::Display for ScopeRefusal {
    /// Give the byte position as query syntax errors do.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for ScopeRefusal {}

fn refusal(kind: ScopeRefusalKind, offset: usize, message: impl Into<String>) -> ScopeRefusal {
    ScopeRefusal { kind, offset, message: message.into() }
}

fn unsupported(offset: usize, message: impl Into<String>) -> ScopeRefusal {
    refusal(ScopeRefusalKind::Unsupported, offset, message)
}

/// The values one selector may take: one scope term before its names are resolved.
struct Term<'a> {
    field: TextField,
    offset: usize,
    values: Vec<(&'a str, usize)>,
}

impl Term<'_> {
    /// Resolve every value, collapsing repeats, into the ascending order scopes store.
    fn resolve<Id: Ord>(&self, find: impl Fn(&str, usize) -> Result<Id, ScopeRefusal>) -> Result<Vec<Id>, ScopeRefusal> {
        let ids = self.values.iter().map(|&(value, offset)| find(value, offset)).collect::<Result<BTreeSet<_>, _>>()?;
        if ids.len() > MAX_SCOPE_IDS {
            return Err(unsupported(self.offset, format!("A rule scope term lists at most {MAX_SCOPE_IDS} ids.")));
        }
        Ok(ids.into_iter().collect())
    }
}

/// Split the `and` operands into one term per selector.
fn conjunction<'a>(expression: &'a Expression, terms: &mut Vec<Term<'a>>) -> Result<(), ScopeRefusal> {
    if let ExpressionKind::And(children) = &expression.kind {
        return children.iter().try_for_each(|child| conjunction(child, terms));
    }
    let offset = expression.span.start;
    let mut term = None;
    alternatives(expression, offset, &mut term)?;
    let Some(term) = term else { return Ok(()) };
    if terms.iter().any(|earlier| earlier.field == term.field) {
        return Err(unsupported(offset, "A rule scope uses each selector once; join alternatives for one selector with 'or'."));
    }
    terms.push(term);
    Ok(())
}

/// Collect the alternatives of one term, all equality tests on one supported selector.
fn alternatives<'a>(expression: &'a Expression, group: usize, term: &mut Option<Term<'a>>) -> Result<(), ScopeRefusal> {
    let offset = expression.span.start;
    match &expression.kind {
        ExpressionKind::Or(children) => children.iter().try_for_each(|child| alternatives(child, group, term)),
        ExpressionKind::And(_) => Err(unsupported(offset, "A rule scope cannot hold 'and' inside 'or'; write one rule per alternative.")),
        ExpressionKind::Not(_) => Err(unsupported(offset, "A rule scope cannot exclude objects.")),
        ExpressionKind::Constant(_) => {
            Err(unsupported(offset, "A rule scope accepts 'true' only as the whole query, for every object on the board, and never 'false'."))
        }
        ExpressionKind::Predicate(Predicate::Number { .. }) => Err(unsupported(offset, "A rule scope cannot compare numeric properties.")),
        ExpressionKind::Predicate(Predicate::Text { field, comparison, value }) => {
            if matches!(field, TextField::PartReference | TextField::Footprint) {
                return Err(unsupported(offset, "A rule scope cannot select individual parts or footprints."));
            }
            if *comparison != Comparison::Equal {
                return Err(unsupported(offset, "A rule scope cannot exclude objects."));
            }
            let term = term.get_or_insert_with(|| Term { field: *field, offset: group, values: Vec::new() });
            if term.field != *field {
                return Err(unsupported(offset, "A rule scope cannot join different selectors with 'or'; write one rule per alternative."));
            }
            term.values.push((value.as_str(), offset));
            Ok(())
        }
    }
}

fn unknown(noun: &str, value: &str, offset: usize) -> ScopeRefusal {
    refusal(ScopeRefusalKind::UnknownValue, offset, format!("Unknown {noun} {value:?}."))
}

/// Look up one name under the object query's rule: a shared name never picks an identity.
fn lookup<Id: Copy + Eq>(catalog: &board_query::Catalog<Id>, field: TextField, noun: &str, value: &str, offset: usize) -> Result<Id, ScopeRefusal> {
    catalog.resolve(field, value, offset).map_err(|error| match error {
        board_query::Error::AmbiguousValue { .. } => {
            refusal(ScopeRefusalKind::AmbiguousValue, offset, format!("The {noun} name {value:?} is ambiguous."))
        }
        _ => unknown(noun, value, offset),
    })
}

impl Project {
    /// Translate object-query text to the rule scope that selects the same objects on `board`.
    /// The scope always names that board, so `true` selects the whole board and no more.
    ///
    /// Accepts `true`, or an `and` of `kind`, `layer`, `net_class`, `part_group` and `net` terms,
    /// each used once with `=`; values of one selector other than `layer` may be joined with `or`.
    /// Layer and net names resolve as in [`crate::Session::query_board_objects`]. Structure is
    /// checked before any name, and one refusal refuses the whole query. A returned scope is valid
    /// for rule creation in this snapshot.
    pub fn scope_from_query(&self, board: Uuid, text: &str) -> Result<Scope, ScopeRefusal> {
        let syntax = query::parse(text).map_err(|error| refusal(ScopeRefusalKind::Syntax(error.kind), error.offset, error.message))?;
        let view = self
            .boards()
            .find(|view| view.target.board == board)
            .ok_or_else(|| refusal(ScopeRefusalKind::UnknownBoard, 0, format!("Unknown board {board}.")))?;
        let mut terms = Vec::new();
        if !matches!(syntax.expression.kind, ExpressionKind::Constant(true)) {
            conjunction(&syntax.expression, &mut terms)?;
        }
        let mut scope = Scope { boards: Some(vec![board]), ..Scope::default() };
        for term in &terms {
            match term.field {
                TextField::Kind => {
                    scope.object_kinds = Some(term.resolve(|value, offset| {
                        ObjectKind::ALL.into_iter().find(|kind| kind.as_str() == value).ok_or_else(|| unknown("object kind", value, offset))
                    })?);
                }
                TextField::Layer => {
                    let mut catalog = board_query::Catalog::default();
                    for layer in view.layers() {
                        catalog.insert(layer.name, layer.id);
                    }
                    let layers = term.resolve(|value, offset| {
                        let id = lookup(&catalog, term.field, "layer", value, offset)?;
                        // A virtual outline can share an authored layer's UUID, but not its name.
                        if !view.setup().is_some_and(|setup| setup.layers().iter().any(|layer| layer.id == id && layer.name == value)) {
                            return Err(unsupported(offset, format!("Layer {value:?} is not in the board setup, so a rule cannot name it.")));
                        }
                        Ok(id)
                    })?;
                    let [layer] = layers[..] else {
                        return Err(unsupported(term.offset, "A rule scope names one layer; write one rule per layer or use a layer group."));
                    };
                    scope.layer = Some(layer);
                }
                TextField::NetClass => {
                    let mut catalog = board_query::Catalog::default();
                    for class in &self.net_classes().definitions {
                        catalog.insert(class.name.clone(), class.id);
                    }
                    scope.net_classes = Some(term.resolve(|value, offset| lookup(&catalog, term.field, "net class", value, offset))?);
                }
                TextField::Net => {
                    let (catalog, _) = board_query::net_catalog(view);
                    let saved = persistent_net_ids(self, None);
                    scope.nets = Some(term.resolve(|value, offset| {
                        let member = lookup(&catalog, term.field, "net", value, offset)?;
                        saved
                            .get(&member)
                            .map(|(id, _)| *id)
                            .ok_or_else(|| unsupported(offset, format!("Net {value:?} has no single saved net identity, so a rule cannot name it.")))
                    })?);
                }
                TextField::PartGroup => {
                    let mut catalog = board_query::Catalog::default();
                    for group in &self.part_groups().groups {
                        catalog.insert(group.name.clone(), group.id);
                    }
                    scope.part_groups = Some(term.resolve(|value, offset| lookup(&catalog, term.field, "part group", value, offset))?);
                }
                TextField::PartReference | TextField::Footprint => {
                    return Err(unsupported(term.offset, "A rule scope cannot select individual parts or footprints."));
                }
            }
        }
        scope.validate(self).map_err(|message| unsupported(0, message))?;
        Ok(scope)
    }
}

/// Decode the board and query text of a translation request, without resolving either.
pub(crate) fn parse_scope_query(value: &Value) -> Result<(Uuid, String), String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        board: Uuid,
        text: String,
    }
    let Raw { board, text } = super::object(value).map_err(|error| error.to_string())?;
    if text.len() > query::MAX_QUERY_BYTES {
        return Err(format!("Query exceeds {} UTF-8 bytes.", query::MAX_QUERY_BYTES));
    }
    Ok((board, text))
}

pub(crate) fn scope_query_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["board","text"],"properties":{
        "board":{"type":"string","format":"uuid"},
        "text":{"type":"string","maxLength":query::MAX_QUERY_BYTES}
    }})
}
