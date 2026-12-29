//! The executor: see the module documentation of [`crate::exec`] for the
//! model (waves) and [`Response`] for the result.
//!
//! The response is built in an arena. Every object and list is a *container*
//! owning a contiguous run of *slots*; a slot holds a leaf value or refers to
//! a container. A deferred field remembers its slot, so later waves fill
//! holes in place, and nulling a subtree is one slot write. Nothing recurses
//! over the data, so arbitrarily deep results are fine.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};

use futures::FutureExt;
use futures::future::{BoxFuture, join_all};
use indexmap::IndexMap;

use super::json::{write_errors, write_json, write_json_str};
use super::{ExecContext, FieldResult, ResolveInfo, ResolveParams, Resolved, Resolver};
use crate::ast::{self, Definition, Document, OperationDefinition, OperationType, Selection, SelectionSet};
use crate::error::{CODE_INTERNAL_ERROR, CODE_VALIDATION_FAILED, FieldError, GqlError, PathSegment};
use crate::gofmt::format_value;
use crate::schema::Schema;
use crate::types::{FieldDef, ObjectDef, TypeDef, TypeRef};
use crate::value::{Map, RowShape, Value};
use crate::values::{get_argument_values, get_variable_values, is_nullish, serialize_enum};

pub struct ExecParams {
    pub schema: Schema,
    /// Must have passed validation against `schema`.
    pub document: Arc<Document>,
    /// Needed when the document has several operations; empty = none.
    pub operation_name: Option<String>,
    /// The raw variable values of the request.
    pub variables: Map,
    pub context: ExecContext,
}

/// The outcome of one execution.
#[derive(Debug, Default)]
pub struct Response {
    data: Option<ResponseData>,
    pub errors: Vec<GqlError>,
}

impl Response {
    /// A response without data: the request failed before (or instead of)
    /// executing.
    pub fn from_errors(errors: Vec<GqlError>) -> Self {
        Self { data: None, errors }
    }
    /// Whether `data` is not null.
    pub fn has_data(&self) -> bool {
        self.data.is_some()
    }
    /// Removes the data, leaving `data: null`.
    pub fn take_data(&mut self) -> Option<ResponseData> {
        self.data.take()
    }
    pub fn clear_data(&mut self) {
        self.data = None;
    }
    /// The data as a value (response keys sorted). For tests and hooks;
    /// [`Response::write_json`] does not need it.
    pub fn data_value(&self) -> Value {
        self.data.as_ref().map(ResponseData::to_value).unwrap_or_default()
    }
    /// Appends `{"data":…}`, plus `"errors":[…]` when there are any.
    pub fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"{\"data\":");
        match &self.data {
            Some(d) => d.write_json(out),
            None => out.extend_from_slice(b"null"),
        }
        if !self.errors.is_empty() {
            out.extend_from_slice(b",\"errors\":");
            write_errors(&self.errors, out);
        }
        out.push(b'}');
    }
    pub fn to_json(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_json(&mut out);
        out
    }
}

/// The result tree of an execution.
pub struct ResponseData {
    slots: Vec<Slot>,
    containers: Vec<Container>,
    /// Per plan: the response keys, in selection order.
    keys: Vec<Vec<Key>>,
}

struct Key {
    name: Arc<str>,
    /// `"name":`, ready to be written.
    json: Box<[u8]>,
}

#[derive(Clone)]
enum Slot {
    /// Null also marks a value that is not there (yet).
    Leaf(Value),
    Container(u32),
}
const EMPTY: Slot = Slot::Leaf(Value::Null);

/// An object or a list. Container 0 is the root object; children always have
/// a higher index than their parent.
struct Container {
    parent: u32,
    /// Which child of the parent this is.
    index: u32,
    /// The slots of the children.
    first: u32,
    len: u32,
    kind: Kind,
    /// Replaced by null; whatever is below it is no longer part of the
    /// response.
    dead: bool,
}
const NO_PARENT: u32 = u32::MAX;

#[derive(Clone, Copy)]
enum Kind {
    Object {
        plan: u32,
    },
    /// The `depth`-th nested list (from 0) of a field's value.
    List {
        plan: u32,
        field: u32,
        depth: u32,
    },
}

impl ResponseData {
    pub fn write_json(&self, out: &mut Vec<u8>) {
        // (container, next child)
        let mut stack: Vec<(u32, u32)> = Vec::new();
        self.open(0, &mut stack, out);
        while let Some((id, next)) = stack.last_mut() {
            let c = &self.containers[*id as usize];
            let keys = match c.kind {
                Kind::Object { plan } => Some(&self.keys[plan as usize]),
                Kind::List { .. } => None,
            };
            let mut child = None;
            while *next < c.len {
                let i = *next;
                *next += 1;
                if i > 0 {
                    out.push(b',');
                }
                if let Some(keys) = keys {
                    out.extend_from_slice(&keys[i as usize].json);
                }
                match &self.slots[(c.first + i) as usize] {
                    Slot::Leaf(v) => write_json(v, out),
                    Slot::Container(id) => {
                        child = Some(*id);
                        break;
                    }
                }
            }
            match child {
                Some(id) => self.open(id, &mut stack, out),
                None => {
                    out.push(if keys.is_some() { b'}' } else { b']' });
                    stack.pop();
                }
            }
        }
    }

    fn open(&self, id: u32, stack: &mut Vec<(u32, u32)>, out: &mut Vec<u8>) {
        out.push(if matches!(self.containers[id as usize].kind, Kind::Object { .. }) { b'{' } else { b'[' });
        stack.push((id, 0));
    }

    pub fn to_value(&self) -> Value {
        let mut built: Vec<Value> = vec![Value::Null; self.containers.len()];
        // Children have higher indexes than their parents.
        for (id, c) in self.containers.iter().enumerate().rev() {
            let slots = &self.slots[c.first as usize..(c.first + c.len) as usize];
            let mut value = |s: &Slot| match s {
                Slot::Leaf(v) => v.clone(),
                Slot::Container(id) => std::mem::take(&mut built[*id as usize]),
            };
            let v = match c.kind {
                Kind::Object { plan } => {
                    let keys = &self.keys[plan as usize];
                    Value::map(keys.iter().zip(slots).map(|(k, s)| (k.name.clone(), value(s))).collect())
                }
                Kind::List { .. } => Value::list(slots.iter().map(value).collect()),
            };
            built[id] = v;
        }
        built.into_iter().next().unwrap_or_default()
    }
}

impl std::fmt::Debug for ResponseData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = Vec::new();
        self.write_json(&mut out);
        f.write_str(&String::from_utf8_lossy(&out))
    }
}

/// Runs one operation of a validated document. A subscription executes like
/// a query on the subscription root: the transport runs it again and again.
pub async fn execute(params: ExecParams) -> Response {
    let ExecParams { schema, document, operation_name, variables, context } = params;
    let started = prepare(&schema, &document, operation_name.as_deref().unwrap_or_default(), &variables);
    let (operation, root, variables) = match started {
        Ok(s) => s,
        Err(e) => return Response::from_errors(vec![e.or_code(CODE_VALIDATION_FAILED)]),
    };
    let fragments = document
        .definitions
        .iter()
        .filter_map(|d| match d {
            Definition::Fragment(f) => Some((&*f.name.value, &**f)),
            _ => None,
        })
        .collect();
    let mut ex = Executor {
        schema: &schema,
        document: &document,
        operation: &operation,
        fragments,
        variables: Arc::new(variables),
        ctx: context,
        plans: Vec::new(),
        plan_ids: HashMap::new(),
        abstract_plans: HashMap::new(),
        row_columns: Vec::new(),
        slots: Vec::new(),
        containers: Vec::new(),
        stack: Vec::new(),
        jobs: Vec::new(),
        any_dead: false,
        budget: YIELD_EVERY,
        errors: Vec::new(),
    };
    ex.run(root).await;
    ex.finish()
}

type Started<'s> = (Arc<OperationDefinition>, &'s ObjectDef, Map);

/// Picks the operation and coerces its variables.
fn prepare<'s>(schema: &'s Schema, doc: &Document, name: &str, variables: &Map) -> Result<Started<'s>, GqlError> {
    let mut operation: Option<&Arc<OperationDefinition>> = None;
    for d in &doc.definitions {
        match d {
            Definition::Operation(op) => {
                if name.is_empty() && operation.is_some() {
                    return Err(GqlError::new("Must provide operation name if query contains multiple operations."));
                }
                if name.is_empty() || op.name.as_ref().is_some_and(|n| &*n.value == name) {
                    operation = Some(op);
                }
            }
            Definition::Fragment(_) => {}
            Definition::TypeSystem { kind, .. } => {
                return Err(GqlError::new(format!("GraphQL cannot execute a request containing a {kind}")));
            }
        }
    }
    let Some(op) = operation else {
        return Err(GqlError::new(if name.is_empty() {
            "Must provide an operation.".to_string()
        } else {
            format!("Unknown operation named \"{name}\".")
        }));
    };
    let variables = get_variable_values(schema, &op.variable_definitions, variables)?;
    let (root, plural) = match op.operation {
        OperationType::Query => return Ok((op.clone(), schema.query_type(), variables)),
        OperationType::Mutation => (schema.mutation_type(), "mutations"),
        OperationType::Subscription => (schema.subscription_type(), "subscriptions"),
    };
    match root {
        Some(root) => Ok((op.clone(), root, variables)),
        None => Err(GqlError::at(format!("Schema is not configured for {plural}"), vec![op.loc.into()])),
    }
}

/// The fields to resolve on one runtime type below one set of selection sets.
struct Plan<'s> {
    ty: &'s ObjectDef,
    fields: Vec<FieldPlan<'s>>,
}

struct FieldPlan<'s> {
    key: Arc<str>,
    name: Arc<str>,
    nodes: Vec<Arc<ast::Field>>,
    def: &'s FieldDef,
    /// The innermost type of the field.
    named: &'s TypeDef,
    args: Arc<Map>,
    resolve: Resolve<'s>,
    /// The plan of the field's value when its type is an object type.
    sub: OnceLock<u32>,
}

impl<'s> FieldPlan<'s> {
    /// The position of this field's value in container `id`.
    fn position(&self, id: u32, plan: u32, index: u32) -> Position<'s> {
        Position { id, index, plan, field: index, ty: &self.def.ty, depth: 0 }
    }
}

/// How a field gets its value.
enum Resolve<'s> {
    Typename,
    /// Reads this key of the parent.
    Key(&'s Arc<str>),
    Call(&'s super::ResolveFn),
}

/// What determines a plan: the addresses of the object type and of the
/// selection sets (schema and document outlive the execution).
type PlanKey = (usize, Vec<usize>);

/// Per field of a plan, the column it reads (`None`: no such column).
type Columns = Arc<[Option<usize>]>;

/// Work in progress: a container whose children are being completed.
enum Frame<'s> {
    Object { id: u32, plan: u32, next: u32, source: Value },
    List { id: u32, next: u32, items: Arc<Vec<Value>>, elem: &'s TypeRef, plan: u32, field: u32, depth: u32 },
}

impl Frame<'_> {
    fn id(&self) -> u32 {
        match self {
            Frame::Object { id, .. } | Frame::List { id, .. } => *id,
        }
    }
}

/// A deferred field value: child `index` of container `id`.
struct Job {
    id: u32,
    index: u32,
    future: BoxFuture<'static, FieldResult>,
}

/// A position in the response whose value is being completed.
struct Position<'s> {
    id: u32,
    index: u32,
    plan: u32,
    field: u32,
    ty: &'s TypeRef,
    /// How many lists of the field's type surround the position.
    depth: u32,
}

enum Completed<'s> {
    Done,
    /// The value is a container: complete its children next.
    Enter(Frame<'s>),
    /// A null reached this container's own position or beyond.
    Dead(u32),
}

/// Fields completed between two voluntary yields, so one huge response does
/// not hold up the other requests of a worker thread.
const YIELD_EVERY: u32 = 1 << 16;

struct Executor<'s> {
    schema: &'s Schema,
    document: &'s Arc<Document>,
    operation: &'s Arc<OperationDefinition>,
    fragments: HashMap<&'s str, &'s ast::FragmentDefinition>,
    variables: Arc<Map>,
    /// The scope of the root field(s) being executed.
    ctx: ExecContext,
    plans: Vec<Arc<Plan<'s>>>,
    plan_ids: HashMap<PlanKey, u32>,
    /// (plan, field, runtime type) to the plan of an abstract field's value.
    abstract_plans: HashMap<(u32, u32, usize), u32>,
    /// Per plan: where the columns its fields read are in rows of the shape
    /// last seen, so a row costs no hash lookups.
    row_columns: Vec<Option<(Arc<RowShape>, Columns)>>,
    slots: Vec<Slot>,
    containers: Vec<Container>,
    stack: Vec<Frame<'s>>,
    /// The next wave.
    jobs: Vec<Job>,
    any_dead: bool,
    budget: u32,
    errors: Vec<GqlError>,
}

impl<'s> Executor<'s> {
    async fn run(&mut self, root: &'s ObjectDef) {
        let operation = self.operation;
        let plan = self.plan(root, std::iter::once(&*operation.selection_set));
        let fields = self.plans[plan as usize].fields.len() as u32;
        let id = self.container(NO_PARENT, 0, fields, Kind::Object { plan });
        let source = Value::map(Map::new());
        if self.operation.operation != OperationType::Mutation {
            self.stack.push(Frame::Object { id, plan, next: 0, source });
            return self.settle().await;
        }
        let request = self.ctx.clone();
        for index in 0..fields {
            self.ctx = request.new_scope();
            let fields = self.plans[plan as usize].clone();
            let done = self.field(id, plan, &fields, index, &source);
            self.follow(done);
            self.settle().await;
            if self.containers[id as usize].dead {
                return;
            }
        }
    }

    /// Completes everything on the stack, and wave after wave of what that
    /// defers.
    async fn settle(&mut self) {
        loop {
            while !self.drain() {
                tokio::task::yield_now().await;
            }
            let jobs = std::mem::take(&mut self.jobs);
            let mut positions = Vec::with_capacity(jobs.len());
            let mut futures = Vec::with_capacity(jobs.len());
            for job in jobs {
                if !self.is_alive(job.id) {
                    continue;
                }
                positions.push((job.id, job.index));
                let future = job.future;
                // Each root field runs in one of the request's I/O slots.
                let ctx = (job.id == 0).then(|| self.ctx.clone());
                futures.push(async move {
                    let _permit = match &ctx {
                        Some(ctx) => Some(ctx.io_permit().await),
                        None => None,
                    };
                    AssertUnwindSafe(future).catch_unwind().await
                });
            }
            if futures.is_empty() {
                return;
            }
            // Completed in field order, whatever order they finish in: errors
            // are reported deterministically and the next wave is whole.
            let results = join_all(futures).await;
            for ((id, index), result) in positions.into_iter().zip(results) {
                if !self.is_alive(id) {
                    continue;
                }
                let Kind::Object { plan } = self.containers[id as usize].kind else { continue };
                let field = &self.plans[plan as usize].fields[index as usize];
                let at = field.position(id, plan, index);
                let result = result.unwrap_or_else(|panic| Err(panicked(&field.name, &*panic)));
                let done = match result {
                    Ok(v) => self.complete(&at, &v),
                    Err(e) => self.fail(&at, e),
                };
                self.follow(done);
                while !self.drain() {
                    tokio::task::yield_now().await;
                }
            }
        }
    }

    /// Works the stack off, depth first. False when the budget ran out.
    fn drain(&mut self) -> bool {
        while let Some(frame) = self.stack.pop() {
            if self.budget == 0 {
                self.budget = YIELD_EVERY;
                self.stack.push(frame);
                return false;
            }
            match frame {
                Frame::Object { id, plan, next, source } => self.object(id, plan, next, source),
                Frame::List { id, next, items, elem, plan, field, depth } => {
                    self.list(id, next, items, elem, plan, field, depth)
                }
            }
        }
        true
    }

    /// Resolves the fields of an object from `next` on, until one of them
    /// has to be descended into.
    fn object(&mut self, id: u32, plan_id: u32, mut next: u32, source: Value) {
        let plan = self.plans[plan_id as usize].clone();
        let columns = match &source {
            Value::Row(r) => Some(self.columns(plan_id, &plan, r.shape())),
            _ => None,
        };
        while let Some(f) = plan.fields.get(next as usize) {
            let index = next;
            next += 1;
            self.budget = self.budget.saturating_sub(1);
            let done = match (&columns, &source, &f.resolve) {
                (Some(columns), Value::Row(row), Resolve::Key(_)) => {
                    let at = f.position(id, plan_id, index);
                    let column = columns.get(index as usize).copied().flatten();
                    match column.and_then(|c| row.values().get(c)) {
                        Some(v) => self.complete(&at, v),
                        // The query did not read it. That is a bug, which
                        // null would pass off as data.
                        None => self.fail(&at, internal_error(&f.name)),
                    }
                }
                _ => self.field(id, plan_id, &plan, index, &source),
            };
            match done {
                Completed::Done => {}
                Completed::Enter(frame) => {
                    if (next as usize) < plan.fields.len() {
                        self.stack.push(Frame::Object { id, plan: plan_id, next, source });
                    }
                    return self.stack.push(frame);
                }
                // This object is off the stack already, and dead.
                Completed::Dead(dead) => return self.unwind(dead),
            }
        }
    }

    /// Calls the resolver of one field and completes or defers its value.
    fn field(&mut self, id: u32, plan_id: u32, plan: &Plan<'s>, index: u32, source: &Value) -> Completed<'s> {
        let Some(f) = plan.fields.get(index as usize) else {
            return Completed::Done;
        };
        let at = f.position(id, plan_id, index);
        match &f.resolve {
            Resolve::Typename => {
                self.set(id, index, Slot::Leaf(Value::Str(plan.ty.name.clone())));
                Completed::Done
            }
            Resolve::Key(key) => self.complete(&at, source.key(key)),
            Resolve::Call(resolver) => match self.call(resolver, plan, f, source, id, index) {
                Resolved::Ready(Ok(v)) => self.complete(&at, &v),
                Resolved::Ready(Err(e)) => self.fail(&at, e),
                Resolved::Deferred(future) => {
                    self.jobs.push(Job { id, index, future });
                    Completed::Done
                }
            },
        }
    }

    fn follow(&mut self, done: Completed<'s>) {
        match done {
            Completed::Done => {}
            Completed::Enter(frame) => self.stack.push(frame),
            Completed::Dead(id) => self.unwind(id),
        }
    }

    /// Completes the elements of a list from `next` on, until one of them
    /// has to be descended into.
    #[allow(clippy::too_many_arguments)]
    fn list(
        &mut self,
        id: u32,
        mut next: u32,
        items: Arc<Vec<Value>>,
        elem: &'s TypeRef,
        plan: u32,
        field: u32,
        depth: u32,
    ) {
        while let Some(v) = items.get(next as usize) {
            let at = Position { id, index: next, plan, field, ty: elem, depth };
            next += 1;
            self.budget = self.budget.saturating_sub(1);
            match self.complete(&at, v) {
                Completed::Done => {}
                Completed::Enter(frame) => {
                    if (next as usize) < items.len() {
                        self.stack.push(Frame::List { id, next, items, elem, plan, field, depth });
                    }
                    return self.stack.push(frame);
                }
                Completed::Dead(dead) => return self.unwind(dead),
            }
        }
    }

    fn call(
        &self,
        f: &super::ResolveFn,
        plan: &Plan<'s>,
        field: &FieldPlan<'s>,
        source: &Value,
        id: u32,
        index: u32,
    ) -> Resolved {
        let (containers, plans) = (&self.containers, &self.plans);
        let path = || path_of(containers, plans, id, index);
        let params = ResolveParams {
            source,
            args: &field.args,
            ctx: &self.ctx,
            info: ResolveInfo {
                field_name: &field.name,
                parent_type: &plan.ty.name,
                return_type: &field.def.ty,
                field_nodes: &field.nodes,
                operation: self.operation,
                document: self.document,
                variables: &self.variables,
                schema: self.schema,
                path: &path,
            },
        };
        match catch_unwind(AssertUnwindSafe(|| f(params))) {
            Ok(r) => r,
            Err(panic) => Resolved::Ready(Err(panicked(&field.name, &*panic))),
        }
    }

    /// Stores a value at its position, checked and serialized for its type.
    fn complete(&mut self, at: &Position<'s>, value: &Value) -> Completed<'s> {
        if let Value::Error(e) = value {
            return self.fail(at, (**e).clone());
        }
        if is_nullish(value) {
            return self.null(at);
        }
        let ty = match at.ty {
            TypeRef::NonNull(t) => &**t,
            t => t,
        };
        if let TypeRef::List(elem) = ty {
            let Value::List(items) = value else {
                let (parent, field) = self.field_name(at);
                return self.fail(
                    at,
                    FieldError::coded(
                        CODE_INTERNAL_ERROR,
                        format!("User Error: expected iterable, but did not find one for field {parent}.{field}."),
                    ),
                );
            };
            let kind = Kind::List { plan: at.plan, field: at.field, depth: at.depth };
            let id = self.container(at.id, at.index, items.len() as u32, kind);
            self.set(at.id, at.index, Slot::Container(id));
            if items.is_empty() {
                return Completed::Done;
            }
            return Completed::Enter(Frame::List {
                id,
                next: 0,
                items: items.clone(),
                elem,
                plan: at.plan,
                field: at.field,
                depth: at.depth + 1,
            });
        }
        let named = self.plans[at.plan as usize].fields[at.field as usize].named;
        let leaf = match named {
            TypeDef::Scalar(s) => match catch_unwind(AssertUnwindSafe(|| (s.serialize)(value))) {
                Ok(v) => v,
                Err(panic) => return self.panicked(at, &*panic),
            },
            TypeDef::Enum(e) => serialize_enum(e, value).map(Value::Str),
            TypeDef::Object(o) => return self.enter(at, o, value),
            TypeDef::Interface(_) | TypeDef::Union(_) => return self.complete_abstract(at, named, value),
            // Schema::new keeps input types out of output positions.
            TypeDef::InputObject(_) => None,
        };
        match leaf {
            Some(v) if !is_nullish(&v) => {
                self.set(at.id, at.index, Slot::Leaf(v));
                Completed::Done
            }
            _ => self.null(at),
        }
    }

    fn complete_abstract(&mut self, at: &Position<'s>, named: &'s TypeDef, value: &Value) -> Completed<'s> {
        let resolve_type = match named {
            TypeDef::Interface(i) => &i.resolve_type,
            TypeDef::Union(u) => &u.resolve_type,
            _ => &None,
        };
        let object = match resolve_type {
            Some(f) => match catch_unwind(AssertUnwindSafe(|| f(value))) {
                Ok(o) => o,
                Err(panic) => return self.panicked(at, &*panic),
            },
            // Without resolve_type, the first possible type whose is_type_of
            // accepts the value (graphql-go's default type resolver).
            None => {
                let accepts = |o: &ObjectDef| o.is_type_of.is_some_and(|f| f(value));
                match catch_unwind(AssertUnwindSafe(|| {
                    let schema = self.schema;
                    let fits = |n: &&Arc<str>| matches!(schema.get_type(n), Some(TypeDef::Object(o)) if accepts(o));
                    schema.possible_types(named.name()).iter().find(fits).cloned()
                })) {
                    Ok(o) => o,
                    Err(panic) => return self.panicked(at, &*panic),
                }
            }
        };
        let name = named.name();
        let Some(object) = object else {
            let (parent, field) = self.field_name(at);
            return self.fail(
                at,
                FieldError::coded(
                    CODE_INTERNAL_ERROR,
                    format!(
                        "Abstract type {name} must resolve to an Object type at runtime for field {parent}.{field} \
                         with value \"{}\", received \"<nil>\".",
                        format_value(value)
                    ),
                ),
            );
        };
        match self.schema.get_type(&object) {
            Some(TypeDef::Object(o)) if self.schema.is_possible_type(name, &object) => self.enter(at, o, value),
            _ => self.fail(
                at,
                FieldError::coded(
                    CODE_INTERNAL_ERROR,
                    format!("Runtime Object type \"{object}\" is not a possible type for \"{name}\"."),
                ),
            ),
        }
    }

    fn enter(&mut self, at: &Position<'s>, object: &'s ObjectDef, source: &Value) -> Completed<'s> {
        let plan = self.sub_plan(at, object);
        let len = self.plans[plan as usize].fields.len() as u32;
        let id = self.container(at.id, at.index, len, Kind::Object { plan });
        self.set(at.id, at.index, Slot::Container(id));
        if len == 0 {
            return Completed::Done;
        }
        Completed::Enter(Frame::Object { id, plan, next: 0, source: source.clone() })
    }

    /// The plan for a field's value of this runtime type.
    fn sub_plan(&mut self, at: &Position<'s>, object: &'s ObjectDef) -> u32 {
        let field = &self.plans[at.plan as usize].fields[at.field as usize];
        // An abstract field may be of another type for every value.
        let fixed = matches!(field.named, TypeDef::Object(_));
        let abstract_key = (at.plan, at.field, std::ptr::from_ref(object) as usize);
        let known = if fixed { field.sub.get() } else { self.abstract_plans.get(&abstract_key) };
        if let Some(plan) = known {
            return *plan;
        }
        let parent = self.plans[at.plan as usize].clone();
        let field = &parent.fields[at.field as usize];
        let plan = self.plan(object, field.nodes.iter().filter_map(|n| n.selection_set.as_deref()));
        if fixed {
            field.sub.get_or_init(|| plan);
        } else {
            self.abstract_plans.insert(abstract_key, plan);
        }
        plan
    }

    /// Completes a position with null.
    fn null(&mut self, at: &Position<'s>) -> Completed<'s> {
        if !at.ty.is_non_null() {
            return Completed::Done; // slots start out as null
        }
        let (parent, field) = self.field_name(at);
        let message = format!("Cannot return null for non-nullable field {parent}.{field}.");
        self.fail(at, FieldError::coded(CODE_INTERNAL_ERROR, message))
    }

    fn panicked(&mut self, at: &Position<'s>, panic: &(dyn Any + Send)) -> Completed<'s> {
        let e = panicked(self.field_name(at).1, panic);
        self.fail(at, e)
    }

    /// Reports an error at a position and nulls the closest nullable
    /// position at or above it.
    fn fail(&mut self, at: &Position<'s>, e: FieldError) -> Completed<'s> {
        let nodes = &self.plans[at.plan as usize].fields[at.field as usize].nodes;
        self.errors.push(GqlError {
            message: e.message,
            locations: nodes.iter().map(|n| n.loc.into()).collect(),
            path: Some(self.path(at.id, at.index)),
            extensions: e.extensions,
        });
        let (mut id, mut index) = (at.id, at.index);
        let mut dead = None;
        loop {
            if !self.is_non_null(id, index) {
                self.set(id, index, EMPTY);
                break;
            }
            let c = &mut self.containers[id as usize];
            c.dead = true;
            dead = Some(id);
            if c.parent == NO_PARENT {
                break;
            }
            (id, index) = (c.parent, c.index);
        }
        match dead {
            Some(id) => {
                self.any_dead = true;
                Completed::Dead(id)
            }
            None => Completed::Done,
        }
    }

    /// Drops the work below a dead container. The frames above it on the
    /// stack are its descendants; when it is not on the stack itself (all of
    /// its children were visited), only those of its descendants are left.
    fn unwind(&mut self, dead: u32) {
        if let Some(i) = self.stack.iter().position(|f| f.id() == dead) {
            self.stack.truncate(i);
            return;
        }
        while let Some(f) = self.stack.last() {
            if self.is_alive(f.id()) {
                break;
            }
            self.stack.pop();
        }
    }

    fn is_alive(&self, mut id: u32) -> bool {
        if !self.any_dead {
            return true;
        }
        while id != NO_PARENT {
            let c = &self.containers[id as usize];
            if c.dead {
                return false;
            }
            id = c.parent;
        }
        true
    }

    fn is_non_null(&self, id: u32, index: u32) -> bool {
        match self.containers[id as usize].kind {
            Kind::Object { plan } => self.plans[plan as usize].fields[index as usize].def.ty.is_non_null(),
            Kind::List { plan, field, depth } => {
                let mut ty = &self.plans[plan as usize].fields[field as usize].def.ty;
                let mut lists = depth + 1;
                while lists > 0 {
                    match ty {
                        TypeRef::NonNull(t) => ty = t,
                        TypeRef::List(t) => {
                            ty = t;
                            lists -= 1;
                        }
                        TypeRef::Named(_) => break,
                    }
                }
                ty.is_non_null()
            }
        }
    }

    fn path(&self, id: u32, index: u32) -> Vec<PathSegment> {
        path_of(&self.containers, &self.plans, id, index)
    }

    /// The names of the parent type and the field a position belongs to.
    fn field_name(&self, at: &Position<'s>) -> (&Arc<str>, &Arc<str>) {
        let plan = &self.plans[at.plan as usize];
        (&plan.ty.name, &plan.fields[at.field as usize].name)
    }

    fn set(&mut self, id: u32, index: u32, v: Slot) {
        let i = self.containers[id as usize].first + index;
        self.slots[i as usize] = v;
    }

    fn container(&mut self, parent: u32, index: u32, len: u32, kind: Kind) -> u32 {
        let first = self.slots.len() as u32;
        self.slots.resize(self.slots.len() + len as usize, EMPTY);
        self.containers.push(Container { parent, index, first, len, kind, dead: false });
        self.containers.len() as u32 - 1
    }

    /// The columns the plan's fields read, in rows of this shape.
    fn columns(&mut self, id: u32, plan: &Plan<'s>, shape: &Arc<RowShape>) -> Columns {
        if let Some((s, columns)) = &self.row_columns[id as usize]
            && Arc::ptr_eq(s, shape)
        {
            return columns.clone();
        }
        let columns: Columns = plan
            .fields
            .iter()
            .map(|f| match &f.resolve {
                Resolve::Key(k) => {
                    let column = shape.position(k);
                    if column.is_none() {
                        tracing::error!(r#type = &*plan.ty.name, field = &*f.name, column = %k, "column missing from a row");
                    }
                    column
                }
                _ => None,
            })
            .collect();
        self.row_columns[id as usize] = Some((shape.clone(), columns.clone()));
        columns
    }

    /// The plan for these selection sets on this type, made on first use.
    fn plan<'a>(&mut self, ty: &'s ObjectDef, sets: impl Iterator<Item = &'a SelectionSet> + Clone) -> u32
    where
        's: 'a,
    {
        let key = (std::ptr::from_ref(ty) as usize, sets.clone().map(|s| std::ptr::from_ref(s) as usize).collect());
        if let Some(id) = self.plan_ids.get(&key) {
            return *id;
        }
        let collected = self.collect(ty, sets);
        let fields = collected.into_iter().filter_map(|(key, nodes)| self.plan_field(ty, key, nodes)).collect();
        let id = self.plans.len() as u32;
        self.plans.push(Arc::new(Plan { ty, fields }));
        self.row_columns.push(None);
        self.plan_ids.insert(key, id);
        id
    }

    /// `None` for a field the type does not have: it is left out.
    fn plan_field(&self, ty: &'s ObjectDef, key: Arc<str>, nodes: Vec<Arc<ast::Field>>) -> Option<FieldPlan<'s>> {
        let node = nodes.first()?;
        let name = node.name.value.clone();
        let def = self.schema.field_def(&ty.name, &name)?;
        let resolve = match &def.resolver {
            _ if &*name == "__typename" => Resolve::Typename,
            // The schema's own copy of the name lives long enough.
            Resolver::Default => Resolve::Key(ty.fields.get_key_value(&name)?.0),
            Resolver::Key(k) => Resolve::Key(k),
            Resolver::Fn(f) => Resolve::Call(f),
        };
        Some(FieldPlan {
            named: self.schema.get_type(def.ty.base())?,
            args: Arc::new(get_argument_values(self.schema, &def.args, &node.arguments, &self.variables)),
            key,
            name,
            def,
            resolve,
            nodes,
            sub: OnceLock::new(),
        })
    }

    /// Merges the fields the selection sets apply to a type by response key.
    /// Iterative: a document may chain any number of fragments.
    fn collect<'a>(
        &self,
        ty: &ObjectDef,
        sets: impl Iterator<Item = &'a SelectionSet>,
    ) -> IndexMap<Arc<str>, Vec<Arc<ast::Field>>>
    where
        's: 'a,
    {
        let mut fields: IndexMap<Arc<str>, Vec<Arc<ast::Field>>> = IndexMap::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut stack = Vec::new();
        for set in sets {
            stack.push(set.selections.iter());
            while let Some(selections) = stack.last_mut() {
                let Some(s) = selections.next() else {
                    stack.pop();
                    continue;
                };
                match s {
                    Selection::Field(f) => {
                        if self.included(&f.directives) {
                            fields.entry(f.response_key().clone()).or_default().push(f.clone());
                        }
                    }
                    Selection::InlineFragment(f) => {
                        if self.included(&f.directives) && self.applies(f.type_condition.as_ref(), ty) {
                            stack.push(f.selection_set.selections.iter());
                        }
                    }
                    Selection::FragmentSpread(s) => {
                        if self.included(&s.directives)
                            && visited.insert(&s.name.value)
                            && let Some(f) = self.fragments.get(&*s.name.value).copied()
                            && self.applies(Some(&f.type_condition), ty)
                        {
                            stack.push(f.selection_set.selections.iter());
                        }
                    }
                }
            }
        }
        fields
    }

    /// Applies @skip and @include, in this order of precedence.
    fn included(&self, directives: &[ast::Directive]) -> bool {
        let condition = |name: &str| {
            let node = directives.iter().rev().find(|d| &*d.name.value == name)?;
            let def = self.schema.directive(name)?;
            get_argument_values(self.schema, &def.args, &node.arguments, &self.variables).get("if")?.as_bool()
        };
        directives.is_empty() || (condition("skip") != Some(true) && condition("include") != Some(false))
    }

    fn applies(&self, condition: Option<&ast::NamedType>, ty: &ObjectDef) -> bool {
        condition.is_none_or(|c| c.name.value == ty.name || self.schema.is_possible_type(&c.name.value, &ty.name))
    }

    fn finish(self) -> Response {
        if self.containers.first().is_none_or(|root| root.dead) {
            return Response { data: None, errors: self.errors };
        }
        let keys = self
            .plans
            .iter()
            .map(|p| {
                p.fields
                    .iter()
                    .map(|f| {
                        let mut json = Vec::with_capacity(f.key.len() + 3);
                        write_json_str(&f.key, &mut json);
                        json.push(b':');
                        Key { name: f.key.clone(), json: json.into() }
                    })
                    .collect()
            })
            .collect();
        Response {
            data: Some(ResponseData { slots: self.slots, containers: self.containers, keys }),
            errors: self.errors,
        }
    }
}

/// What clients see of a bug. The details may tell about code or data, so
/// they only go to the log.
fn internal_error(field: &str) -> FieldError {
    FieldError::coded(CODE_INTERNAL_ERROR, format!("field {field}: internal error"))
}

/// Logs the panic of a field and returns the error it reports.
fn panicked(field: &str, panic: &(dyn Any + Send)) -> FieldError {
    let what = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("An unknown error occurred.");
    tracing::error!(field, panic = what, "resolver panicked");
    internal_error(field)
}

#[cfg(test)]
#[path = "executor_tests.rs"]
mod tests;

/// The response path of a slot: its keys and list indexes from the root.
fn path_of(containers: &[Container], plans: &[Arc<Plan<'_>>], mut id: u32, mut index: u32) -> Vec<PathSegment> {
    let mut path = Vec::new();
    while id != NO_PARENT {
        let c = &containers[id as usize];
        path.push(match c.kind {
            Kind::Object { plan } => PathSegment::Key(plans[plan as usize].fields[index as usize].key.clone()),
            Kind::List { .. } => PathSegment::Index(index as usize),
        });
        (id, index) = (c.parent, c.index);
    }
    path.reverse();
    path
}
