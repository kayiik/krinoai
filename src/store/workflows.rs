//! Versioned workflow definitions, separate from session progress cards.
//!
//! Ontology naming (docs/ontology-naming.md): a `WorkflowDef` is the user
//! template in the global library (no workspace/project on the template);
//! a `WorkflowStep` is a slot in that template and does no work itself.
//! `max_attempts` is a send-back budget (how many revising tasks one step
//! may get), not a retry limit.
//!
//! Slice 3.4 (step schema v2): `WorkflowDef.version` is 1 or 2. Version 1
//! is the kinds that shipped (`mission`, `script`, `parallel`, `gate`) and
//! stays accepted so stored definitions keep running unmodified. Version 2
//! is the typed schema: `task` replaces `mission` (a `role`, not a named
//! agent), steps may declare JSON Schema `input_schema`/`output_schema`, a
//! `gate_policy` and `constraints`, and every kind carries a
//! `failure_policy` plus (for executing steps) a `retry_limit`.
//! The engine executes the new kinds in slice 3.6; slice 3.4 is
//! definition + validation, except for the `task` bridge in
//! `workflow_runs.rs` that materialises a task step like a mission so the
//! migrated PR blueprint keeps running. Slice 3.10 records the role
//! resolution as a RoleBinding at run start (roles resolve by agent
//! name when no requirement is declared, and against the requirement
//! when one is).
#![allow(dead_code)] // Consumed by the subsequent workflow runtime and operator API tasks.

use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Debug)]
pub struct WorkflowRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub definition: WorkflowDef,
    pub revision: i64,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDef {
    pub steps: Vec<WorkflowStep>,
    /// Send-back budget: how many revising tasks one step may get (default
    /// 10). This is NOT a retry limit — transient retries are counted in
    /// `task_attempts`, and the per-step retry limit belongs to the failure
    /// policy (later slice). See docs/ontology-naming.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    /// Schema version: 1 is the shipped kinds (`mission`, `script`,
    /// `parallel`, `gate`); 2 is the typed schema (`task` with a role,
    /// JSON Schema I/O, `gate_policy`, `constraints`). Absent means 1.
    /// A version 1 definition is accepted as stored; a version 2
    /// definition must use the new kinds (see `check_step_versions`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// JSON Schema the run's `inputs` object must satisfy, when present.
    /// Checked at run start (slice 3.4); per-step input schemas are
    /// checked for root steps there too, and at materialisation in 3.6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
}

pub const DEFAULT_MAX_ATTEMPTS: u32 = 10;

/// What a step does when its retries are exhausted (ontology p.25).
/// The default is `fail_run`, which is the behaviour every step had
/// before this field existed.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    #[default]
    FailRun,
    PauseForOperator,
    CompensateAndStop,
}

/// A declared compensating action for a step (slice 3.5). The declaration
/// is the record: slice 3.5 runs no external call for it, it only records
/// whether the declaration exists. A step with no declaration has no
/// compensation, and a `compensate_and_stop` run escalates for it.
/// Authors declare a no-op action (for example "read-only; nothing to
/// undo") on effect-free steps so they do not force an escalation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompensationDecl {
    pub action: String,
}

/// A deterministic exit condition for a loop (ontology p.22): the
/// conditions in `all` must all hold, and at least one condition in
/// `any` must hold (an empty list is vacuous). Each condition reads one
/// named output of a body step — the step's settled output value, or a
/// dotted path into it when the output is a JSON object. There is no
/// expression language to mis-parse: the runtime evaluates these
/// structurally, so `until` can never mean something the author did
/// not write.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopUntil {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<LoopCondition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub any: Vec<LoopCondition>,
}

/// One loop exit condition: exactly one of `equals`, `not_equals` or
/// `contains` must be present. `contains` is a substring match on a
/// string output, or membership on an array output.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopCondition {
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_equals: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<Value>,
}

/// One split branch (ontology p.22): the role that does the branch
/// work, its typed I/O, and the brief it runs from. `title` / `brief` /
/// `done_when` are templates rendered with the run inputs plus the
/// branch item as `{{inputs.item}}`; when absent the branch runs under
/// a derived title and a brief naming its item. `retry_limit` and
/// `failure_policy` override the split step's, which the branch
/// otherwise inherits. `role_requirement` (slice 3.10) is the Role
/// requirement the branch's agent must satisfy, resolved like any
/// task role at run start.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BranchDef {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_requirement: Option<RoleRequirement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_policy: Option<FailurePolicy>,
}

/// What a split does when it fans out to zero items (ontology p.22).
/// `skip_join` completes the split and skips its join; `fail` fails
/// the split through its failure policy; `pause` blocks the run for
/// the operator (the run stays blocked until the operator cancels it —
/// the inputs are pinned, so no operator action can supply items).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SplitOnEmpty {
    #[default]
    SkipJoin,
    Fail,
    Pause,
}

/// How a join combines branch outputs (ontology p.22). `verify`
/// collects the branch outputs as an array; `reconcile` merges them
/// into one value (objects merge key by key with later branches
/// winning, arrays concatenate, anything else collects as an array).
/// Either way the result must satisfy `result_schema` when one is
/// declared — never a raw concatenation.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum JoinStrategy {
    #[default]
    Verify,
    Reconcile,
}

/// What a join does with a branch that exhausted its retries
/// (ontology p.22). `fail` invokes the failed branch's failure policy
/// (the split's, unless the branch overrode it); `exclude` drops the
/// branch from the joined result with its reason recorded; `pause`
/// blocks the run, and resuming re-runs the failed branch.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnBranchFailure {
    #[default]
    Fail,
    Exclude,
    Pause,
}

/// What a wait does when its timeout fires (ontology p.22). `route`
/// names the step to continue at — it must be in the wait's
/// `route_back_to` or be a declared immediate successor. `escalate`
/// blocks the run for the operator (a late event still wakes it);
/// `cancel` cancels the run. Absent when a timeout is set means
/// `escalate`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaitTimeout {
    Route(String),
    Escalate,
    Cancel,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowStep {
    pub key: String,
    #[serde(flatten)]
    pub kind: StepKind,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Display name. Accepted in both versions; display-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Per-step failure policy (slice 3.5). Default `fail_run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_policy: Option<FailurePolicy>,
    /// Transient retries after the first attempt (slice 3.5). Default 0:
    /// the first failure exhausts the step, as before. Only executing
    /// steps (`task`, `mission`, `script`) may declare one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_limit: Option<u32>,
    /// Declared compensating action (slice 3.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compensation: Option<CompensationDecl>,
    /// JSON Schema for the step's input (v2 only). Checked at run start
    /// for root steps and at materialisation in slice 3.6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// JSON Schema for the step's output (v2 only). Checked when the step
    /// settles; a mismatch fails the step through its failure policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

impl WorkflowStep {
    pub fn effective_failure_policy(&self) -> FailurePolicy {
        self.failure_policy.unwrap_or_default()
    }

    pub fn effective_retry_limit(&self) -> u32 {
        self.retry_limit.unwrap_or(0)
    }
}

/// When a gate is required (ontology p.18). Slice 3.7 enforces
/// `always` and `conditional` (a deterministic expression over typed
/// artifact fields, evaluated by the runtime at gate entry) and records
/// `rule` as an operator-set relaxation rule on the run — its
/// evaluation is a follow-up, so until then a rule gate behaves as
/// `always` (it still requires a decision). A `trust` gate is evaluated
/// at gate entry against the live trust grant (trust-relaxation
/// auto-send slice): covered, it auto-approves; uncovered, it opens
/// for a human decision like `always`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum GateWhen {
    #[default]
    Always,
    Conditional,
    Rule,
    Trust,
}

/// One gate-condition term (slice 3.7): a deterministic comparison over
/// one field of the gated value space. `field` is `inputs.<path>` (a
/// dotted path into the run inputs) or `steps.<key>[.<path>]` (a settled
/// upstream step's output, or a dotted path into it when it is a JSON
/// object). Exactly one operator must be present. `contains` is a
/// substring match on a string value, or membership on an array value;
/// `greater_than` / `less_than` are numeric comparisons. A term naming
/// a missing field, or a path into a value that has none, does not hold
/// — the runtime never guesses.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GateConditionTerm {
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_equals: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub greater_than: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub less_than: Option<f64>,
}

/// A gate condition (slice 3.7): every `all` term must hold and at
/// least one `any` term must hold (an empty list is vacuous). There is
/// no expression language to mis-parse: the runtime evaluates these
/// structurally, so a condition can never mean something the author did
/// not write.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GateCondition {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<GateConditionTerm>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub any: Vec<GateConditionTerm>,
}

/// What happens when a human task passes its due date (ontology p.25):
/// `remind` / `escalate` notify the operator and stay in
/// `awaiting_human`; `pause` pauses the run; `cancel` cancels it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HumanTaskOverdue {
    #[default]
    Remind,
    Escalate,
    Pause,
    Cancel,
}

/// Who evaluates a gate: the runtime (a deterministic expression), the
/// operator, or an independent reviewer. The bare `independent_reviewer`
/// value names the generic reviewer role; `{"role": "<name>"}` names the
/// reviewing role explicitly, so the schema can forbid the producing role
/// from holding it (ontology p.23).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinEvaluator {
    Runtime,
    IndependentReviewer,
    Operator,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum GateEvaluator {
    Builtin(BuiltinEvaluator),
    ReviewerRole {
        role: String,
    },
}

impl GateEvaluator {
    /// The role that evaluates, when the evaluator is a role at all.
    /// The runtime and the operator are not roles, so they never collide
    /// with a producing role.
    pub fn evaluator_role(&self) -> Option<&str> {
        match self {
            GateEvaluator::Builtin(BuiltinEvaluator::IndependentReviewer) => {
                Some("independent_reviewer")
            }
            GateEvaluator::Builtin(_) => None,
            GateEvaluator::ReviewerRole { role } => Some(role),
        }
    }
}

/// A first-class gate policy (ontology p.18): when the gate is required,
/// who evaluates it, and which steps a request-changes decision may route
/// back to. `route_back_to` is `None` when the policy does not restate
/// the targets — for a gate step the deprecated `send_back_targets`
/// field then still supplies them. `condition` is the deterministic
/// expression a `conditional` gate (or a `runtime` evaluator) is
/// evaluated against. `rule` is the operator-set relaxation rule a
/// `rule` gate records on the run and evaluates at the gate
/// (`try_rule_gate_in`). A `trust` gate's rule is the auto-send declaration
/// (`{"kind":"auto_send","action_kinds":[...]}`), evaluated at gate
/// entry against the live trust grant (see `try_trust_auto_send_in`
/// in workflow_runs.rs).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GatePolicy {
    #[serde(default)]
    pub when: GateWhen,
    pub evaluator: GateEvaluator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_back_to: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<GateCondition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<Value>,
}

/// Slice 3.10: a Role is a first-class requirement — the skills,
/// tools and permissions a step needs (ontology p.16/24) — resolved
/// to a specific agent in a RoleBinding recorded per run. A Role is
/// NOT a new table: the requirement object lives on the step, and
/// the binding (run, role, agent, timestamp) lives in
/// `run_role_bindings` with its history in
/// `run_role_binding_history`. `connection_id` is recorded on the
/// binding as a nullable column for the later Connection slice; no
/// Connection objects exist yet.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoleRequirement {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
}

impl RoleRequirement {
    pub fn validate(&self) -> Result<()> {
        for (field, values) in [
            ("skills", &self.skills),
            ("tools", &self.tools),
            ("permissions", &self.permissions),
        ] {
            if values.len() > 20 {
                return Err(bad(format!(
                    "role_requirement.{field} holds at most 20 entries"
                )));
            }
            for value in values {
                if value.trim().is_empty()
                    || value.len() > 128
                    || value.chars().any(char::is_control)
                {
                    return Err(bad(format!(
                        "role_requirement.{field} entries must be 1..=128 characters without control characters"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Separation-of-duties constraints on a task step (ontology p.16).
/// `not_same_agent_as` names a step key; the agent bound to that step
/// must differ from the agent bound to this one. Checked against step
/// keys at definition time; the binding itself is checked at run time
/// (slice 3.10), except when both steps are statically bound to the same
/// agent or role, which validation rejects outright.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskConstraints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_same_agent_as: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepKind {
    Script {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "script_timeout")]
        timeout_seconds: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd_subdir: Option<String>,
        /// #19: declared external effect kind (one of the
        /// irreversible auto-send kinds, e.g. `external_publish` for
        /// creating a pull request). A declared effect is recorded
        /// as a no-lookup external intent: if the script's outcome
        /// is uncertain (failure or interruption after dispatch),
        /// the run pauses for operator verification instead of
        /// retrying and possibly writing twice. Absent: an ordinary
        /// local script with the usual retry semantics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_effect: Option<String>,
        #[serde(default)]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
    Mission {
        agent: String,
        title: String,
        brief: String,
        done_when: String,
        /// GitHub Connections slice: when "github", the step's agent
        /// works through a GitHub connection (a run binding, the
        /// task's connection, or the agent's unique grant). Templates
        /// must NOT pin a concrete connection id — only the kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permissions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        isolation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stance: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_addons: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
    /// Slice 3.4: the version 2 task kind. `role` is a role name, not a
    /// named agent: it resolves to an agent at run start (slice 3.10
    /// records the resolution as a RoleBinding; the bridge in
    /// `workflow_runs.rs` resolved the role by agent name until then).
    /// `role_requirement` (slice 3.10) is the Role requirement the
    /// bound agent must satisfy — skills, tools, permissions — when
    /// present. The execution fields mirror `Mission` so a task step
    /// materialises exactly like one today; typed I/O (`input_schema` /
    /// `output_schema`) lives on `WorkflowStep`, shared by every kind.
    Task {
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_requirement: Option<RoleRequirement>,
        title: String,
        brief: String,
        done_when: String,
        /// GitHub Connections slice: when "github", the step needs a
        /// bound connection at run start (explicit per-role binding,
        /// or the bound agent's unique grant). Absent means no
        /// connection. A concrete connection id is never declared here.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permissions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        isolation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stance: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_addons: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gate_policy: Option<GatePolicy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        constraints: Option<TaskConstraints>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
    /// Slice 3.7, version 2 only: work owned by a person (ontology
    /// p.23) — W03's "a person merges", W19's coordinator contacting
    /// people. A Human Task is a Task whose owner is a person: it has
    /// an input, a saved output and a done condition like any task, and
    /// it may have a gate before it, but it is scheduled, notified and
    /// waited on as work, not as a decision. The run waits in
    /// `awaiting_human` while it is assigned; `due_after_seconds`
    /// sets its due date relative to assignment, and `on_overdue`
    /// (default `remind`) decides what the overdue sweep does.
    HumanTask {
        title: String,
        brief: String,
        done_when: String,
        /// Multi-user: the named person this task is assigned to
        /// (a first-class identity string, no users table yet).
        /// None means "any person / the operator".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assignee: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_after_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_overdue: Option<HumanTaskOverdue>,
    },
    Parallel {
        steps: Vec<WorkflowStep>,
    },
    Gate {
        prompt: String,
        /// Deprecated alias for `gate_policy.route_back_to`: the steps
        /// this gate may route back to on request-changes (SendBack).
        /// A target must be declared here (or in the policy) and be a
        /// strict upstream ancestor; see `decide_workflow_gate`. It
        /// always serializes (even empty): script trust compares the
        /// stored definition to the approved JSON exactly, so omitting
        /// an empty list would break previously approved definitions.
        #[serde(default)]
        send_back_targets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gate_policy: Option<GatePolicy>,
        /// The exact artifact version this gate decides on (slice 3.9
        /// gives it a registry to check against; until then it is a
        /// nonempty label).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_input: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
    /// Slice 3.6, version 2 only: repeat the body steps in order until
    /// `until` holds, then exit to the next step. Hitting
    /// `max_iterations` follows the step's failure policy. There is no
    /// `route_back_to` on a loop — the ontology removed it; body steps
    /// + `until` + next already express re-entry and exit. Each
    /// iteration with new feedback is a new Task (3.3 rule): body rows
    /// carry the iteration, and when `feedback_input` is set the
    /// previous iteration's body outputs travel into the next
    /// iteration's briefs under that label. A body holds task, mission,
    /// script and gate steps only; control steps do not nest.
    Loop {
        body_steps: Vec<WorkflowStep>,
        until: LoopUntil,
        max_iterations: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback_input: Option<String>,
    },
    /// Slice 3.6, version 2 only: fan out into parallel branch tasks,
    /// one per item. `fan_out_source` is a template rendering to a JSON
    /// array (usually `{{inputs.items}}` or an upstream step's
    /// summary); `cardinality` is a fixed N, each branch receiving
    /// `{"branch_index": i}` as its item. `branch` is one definition
    /// for homogeneous splits, `branches` one per branch for
    /// heterogeneous ones. Branch tasks are isolated per branch
    /// (`isolation: worktree`) and inherit the split's `retry_limit`
    /// and `failure_policy` unless the branch overrides them. Every
    /// split is joined by exactly one `Join` step.
    Split {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fan_out_source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cardinality: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<BranchDef>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        branches: Vec<BranchDef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        isolation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_empty: Option<SplitOnEmpty>,
    },
    /// Slice 3.6, version 2 only: collect a split's branch outputs and
    /// combine them into one result satisfying `result_schema`. A join
    /// depends on exactly one split, and that split is joined by no
    /// other join.
    Join {
        #[serde(default)]
        strategy: JoinStrategy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_schema: Option<Value>,
        #[serde(default)]
        on_branch_failure: OnBranchFailure,
    },
    /// Slice 3.6, version 2 only: sleep until an event matching
    /// `event_key` + `correlation_key` arrives, or the timeout fires.
    /// A waiting run holds state and consumes nothing. `event_key` and
    /// `correlation_key` are templates rendered when the step starts.
    /// `route_back_to` lists the steps a timeout may route to; a
    /// timeout target must be in that list or be a declared immediate
    /// successor of the wait.
    Wait {
        event_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        correlation_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_timeout: Option<WaitTimeout>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route_back_to: Option<Vec<String>>,
    },
}

type Graph = BTreeMap<String, BTreeSet<String>>;

fn script_timeout() -> u32 { 300 }

pub(crate) fn local_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        path.is_absolute() && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    { path.is_absolute() && !path.to_string_lossy().starts_with("//") }
}

/// Conditional destinations: (label -> step keys, fallback step keys).
pub type Routing<'a> = (&'a BTreeMap<String, Vec<String>>, &'a [String]);

impl StepKind {
    pub fn routing(&self) -> Option<Routing<'_>> {
        match self {
            StepKind::Script { routes, default_route, .. }
                | StepKind::Mission { routes, default_route, .. }
                | StepKind::Task { routes, default_route, .. }
                | StepKind::Gate { routes, default_route, .. }
                if !routes.is_empty() || !default_route.is_empty() => Some((routes, default_route)),
            _ => None,
        }
    }

    /// The steps a gate may route back to on request-changes: the
    /// `gate_policy` restatement when the policy declares one, else the
    /// deprecated `send_back_targets` alias. `None` for non-gate steps.
    pub fn gate_route_back_to(&self) -> Option<&[String]> {
        match self {
            StepKind::Gate { gate_policy, send_back_targets, .. } => Some(
                gate_policy
                    .as_ref()
                    .and_then(|policy| policy.route_back_to.as_deref())
                    .unwrap_or(send_back_targets),
            ),
            _ => None,
        }
    }

    /// Slice 3.7: the effective gate policy of a step that carries one.
    /// A Gate step without a policy gets the v1 default (always,
    /// operator, its `send_back_targets`); a Gate step with a policy
    /// keeps it, falling back to `send_back_targets` when the policy
    /// does not restate the targets; a Task step contributes its own
    /// policy. Every other kind has no gate policy.
    pub fn effective_gate_policy(&self) -> Option<GatePolicy> {
        match self {
            StepKind::Gate {
                gate_policy,
                send_back_targets,
                ..
            } => Some(match gate_policy {
                Some(policy) => {
                    let mut policy = policy.clone();
                    if policy.route_back_to.is_none() {
                        policy.route_back_to = Some(send_back_targets.clone());
                    }
                    policy
                }
                None => GatePolicy {
                    when: GateWhen::Always,
                    evaluator: GateEvaluator::Builtin(BuiltinEvaluator::Operator),
                    route_back_to: Some(send_back_targets.clone()),
                    condition: None,
                    rule: None,
                },
            }),
            StepKind::Task { gate_policy, .. } => gate_policy.clone(),
            _ => None,
        }
    }

    /// A split's `on_empty`, defaulting to skipping the join.
    pub fn effective_on_empty(&self) -> SplitOnEmpty {
        match self {
            StepKind::Split { on_empty, .. } => on_empty.unwrap_or_default(),
            _ => SplitOnEmpty::default(),
        }
    }

    /// The branch definitions of a split: the single homogeneous
    /// definition, or the heterogeneous list. Empty for non-splits.
    pub fn split_branches(&self) -> Vec<&BranchDef> {
        match self {
            StepKind::Split { branch, branches, .. } => branch
                .iter()
                .collect::<Vec<_>>()
                .into_iter()
                .chain(branches.iter())
                .collect(),
            _ => Vec::new(),
        }
    }
}

impl WorkflowDef {
    /// The schema version of this definition; absent means 1.
    pub fn version(&self) -> u32 {
        self.version.unwrap_or(1)
    }

    pub fn attempt_limit(&self) -> i64 {
        self.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS).into()
    }

    pub fn has_scripts(&self) -> bool {
        fn contains(steps: &[WorkflowStep]) -> bool {
            steps.iter().any(|s| match &s.kind {
                StepKind::Script { .. } => true,
                StepKind::Parallel { steps } => contains(steps),
                StepKind::Loop { body_steps, .. } => contains(body_steps),
                _ => false,
            })
        }
        contains(&self.steps)
    }

    /// GitHub Connections slice: does any step declare
    /// `connection_kind: "github"` (task, mission, loop body, or
    /// parallel branch)?
    pub fn needs_github(&self) -> bool {
        fn contains(steps: &[WorkflowStep]) -> bool {
            steps.iter().any(|s| match &s.kind {
                StepKind::Task {
                    connection_kind: Some(kind),
                    ..
                }
                | StepKind::Mission {
                    connection_kind: Some(kind),
                    ..
                } => kind == "github",
                StepKind::Parallel { steps } => contains(steps),
                StepKind::Loop { body_steps, .. } => contains(body_steps),
                _ => false,
            })
        }
        contains(&self.steps)
    }

    /// The connection kind a step declares, if any.
    pub fn step_connection_kind(step: &WorkflowStep) -> Option<&str> {
        match &step.kind {
            StepKind::Task {
                connection_kind, ..
            }
            | StepKind::Mission {
                connection_kind, ..
            } => connection_kind.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn needs_configuration(&self) -> bool {
        const MARKERS: [&str; 2] = [
            "__KRINO_CONFIGURE_VERIFIER__",
            "__KRINO_CONFIGURE_VERIFIER__",
        ];
        const RESERVED: [&str; 2] = ["Krino-Setup-Required", "Krino-Setup-Required"];
        fn contains(steps: &[WorkflowStep]) -> bool {
            steps.iter().any(|step| match &step.kind {
                StepKind::Script { command, args, .. } =>
                    MARKERS.iter().chain(RESERVED.iter())
                        .any(|sentinel| command.contains(sentinel))
                    || args.iter().any(|arg| MARKERS.iter().chain(RESERVED.iter())
                        .any(|sentinel| arg.contains(sentinel))),
                StepKind::Parallel { steps } => contains(steps),
                StepKind::Loop { body_steps, .. } => contains(body_steps),
                _ => false,
            })
        }
        contains(&self.steps)
    }
}

pub fn health_blueprint() -> Result<Value> {
    Ok(json!({"name":"Workspace Health Check","description":"Count top-level workspace entries without changing files.",
        "definition":{"steps":[{"key":"inspect","kind":"script","command":std::env::current_exe()?,
        "args":["workspace-health-check"],"timeout_seconds":30},{"key":"review","kind":"gate","depends_on":["inspect"],
        "prompt":"Review the workspace inspection: {{steps.inspect.summary}}","send_back_targets":[]}]}}))
}

pub fn pr_driven_delivery_blueprint(general_id: &str) -> Result<Value> {
    let mut blueprint: Value = serde_json::from_str(include_str!(
        "../../packs/engineering/blueprints/pr-driven-delivery.json"
    ))
    .map_err(|_| internal("Embedded PR-Driven Delivery blueprint is invalid"))?;
    #[cfg(windows)]
    let verifier = r"C:\Krino-Setup-Required\project-verifier.exe";
    #[cfg(not(windows))]
    let verifier = "/Krino-Setup-Required/project-verifier";
    let steps = blueprint["definition"]["steps"].as_array_mut()
        .ok_or_else(|| internal("Embedded PR-Driven Delivery blueprint has no steps"))?;
    let script = steps.iter_mut().find(|step| step["key"] == "local-test")
        .ok_or_else(|| internal("Embedded PR-Driven Delivery blueprint has no verifier step"))?;
    script["command"] = json!(verifier);
    let clarify = steps.iter_mut().find(|step| step["key"] == "clarify")
        .ok_or_else(|| internal("Embedded PR-Driven Delivery blueprint has no clarify step"))?;
    clarify["extra_addons"] = json!([general_id]);
    Ok(blueprint)
}

impl Store {
    pub fn workflow_blueprints(&self) -> Result<Vec<Value>> {
        let mut blueprints = vec![health_blueprint()?];
        if !self.addon_users(ENGINEERING)?.is_empty() {
            let engineering = self.addon(ENGINEERING)?;
            blueprints.extend(
                engineering.contents["blueprints"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        Ok(blueprints)
    }
}

fn nonempty(text: &str, field: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err(bad(format!("{field} must be a nonempty string")));
    }
    Ok(())
}

/// The JSON Schema subset Krino understands, checked with serde_json
/// only. There is no regex engine in this build, so `pattern` is
/// rejected rather than silently unenforced; `$ref` is rejected too —
/// schemas must be inline. Unknown keywords are rejected so a schema
/// that looks valid but means something else cannot slip through.
pub(crate) fn validate_json_schema(schema: &Value) -> Result<()> {
    match schema {
        Value::Bool(_) => Ok(()),
        Value::Object(map) => {
            for (key, value) in map {
                match key.as_str() {
                    "type" => {
                        let types = match value {
                            Value::String(s) => vec![s.as_str()],
                            Value::Array(items) => items
                                .iter()
                                .map(|v| {
                                    v.as_str().ok_or_else(|| {
                                        bad("JSON Schema \"type\" entries must be strings")
                                    })
                                })
                                .collect::<Result<Vec<_>>>()?,
                            _ => {
                                return Err(bad(
                                    "JSON Schema \"type\" must be a string or an array of strings",
                                ))
                            }
                        };
                        for name in types {
                            if !matches!(
                                name,
                                "null" | "boolean"
                                    | "object"
                                    | "array"
                                    | "number"
                                    | "string"
                                    | "integer"
                            ) {
                                return Err(bad(format!(
                                    "JSON Schema \"type\" has unknown type \"{name}\""
                                )));
                            }
                        }
                    }
                    "properties" => {
                        let props = value.as_object().ok_or_else(|| {
                            bad("JSON Schema \"properties\" must be an object")
                        })?;
                        for subschema in props.values() {
                            validate_json_schema(subschema)?;
                        }
                    }
                    "required" => {
                        let required = value.as_array().ok_or_else(|| {
                            bad("JSON Schema \"required\" must be an array of strings")
                        })?;
                        if required.iter().any(|v| !v.is_string()) {
                            return Err(bad(
                                "JSON Schema \"required\" must be an array of strings",
                            ));
                        }
                    }
                    "additionalProperties" => match value {
                        Value::Bool(_) => {}
                        schema => validate_json_schema(schema)?,
                    },
                    "items" => match value {
                        Value::Array(items) => {
                            for subschema in items {
                                validate_json_schema(subschema)?;
                            }
                        }
                        schema => validate_json_schema(schema)?,
                    },
                    "prefixItems" => {
                        let items = value.as_array().ok_or_else(|| {
                            bad("JSON Schema \"prefixItems\" must be an array of schemas")
                        })?;
                        for subschema in items {
                            validate_json_schema(subschema)?;
                        }
                    }
                    "enum" => {
                        if !value
                            .as_array()
                            .is_some_and(|items| !items.is_empty())
                        {
                            return Err(bad("JSON Schema \"enum\" must be a nonempty array"));
                        }
                    }
                    "const" | "default" | "examples" => {}
                    "minimum" | "maximum" | "exclusiveMinimum"
                    | "exclusiveMaximum" => {
                        if !value.is_number() {
                            return Err(bad(format!(
                                "JSON Schema \"{key}\" must be a number"
                            )));
                        }
                    }
                    "minLength" | "maxLength" | "minItems" | "maxItems" => {
                        if !value.as_u64().is_some() {
                            return Err(bad(format!(
                                "JSON Schema \"{key}\" must be a non-negative integer"
                            )));
                        }
                    }
                    "allOf" | "anyOf" | "oneOf" => {
                        let schemas = value.as_array().ok_or_else(|| {
                            bad(format!("JSON Schema \"{key}\" must be an array of schemas"))
                        })?;
                        if schemas.is_empty() {
                            return Err(bad(format!(
                                "JSON Schema \"{key}\" must be a nonempty array"
                            )));
                        }
                        for subschema in schemas {
                            validate_json_schema(subschema)?;
                        }
                    }
                    "not" => validate_json_schema(value)?,
                    "title" | "description" | "format" | "$schema" => {
                        if !value.is_string() {
                            return Err(bad(format!(
                                "JSON Schema \"{key}\" must be a string"
                            )));
                        }
                    }
                    "pattern" => {
                        return Err(bad(
                            "JSON Schema \"pattern\" is not supported: this build has no regex engine",
                        ))
                    }
                    "$ref" => {
                        return Err(bad(
                            "JSON Schema \"$ref\" is not supported: inline the schema",
                        ))
                    }
                    other => {
                        return Err(bad(format!(
                            "JSON Schema keyword \"{other}\" is not supported"
                        )))
                    }
                }
            }
            Ok(())
        }
        _ => Err(bad("A JSON Schema must be an object or a boolean")),
    }
}

fn schema_type_matches(value: &Value, name: &str) -> bool {
    match name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some()
            || value.as_u64().is_some()
            || value.as_f64().is_some_and(|n| n.fract() == 0.0),
        _ => false,
    }
}

/// Validate one JSON value against a structurally valid schema
/// (check it with `validate_json_schema` first). The error names the
/// failing path, so a run-start or step-output rejection says what did
/// not match. Schemas that fail structural validation fail here too,
/// rather than passing silently.
pub(crate) fn validate_against_schema(value: &Value, schema: &Value) -> Result<()> {
    validate_against_schema_at(value, schema, "$")
}

fn validate_against_schema_at(value: &Value, schema: &Value, path: &str) -> Result<()> {
    match schema {
        Value::Bool(true) => Ok(()),
        Value::Bool(false) => Err(bad(format!("{path}: value is forbidden by a false schema"))),
        Value::Object(map) => {
            if let Some(expected) = map.get("type") {
                let names: Vec<&str> = match expected {
                    Value::String(s) => vec![s.as_str()],
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect(),
                    _ => {
                        return Err(bad(format!(
                            "{path}: schema \"type\" is not a string or an array of strings"
                        )))
                    }
                };
                if names.is_empty() || !names.iter().any(|name| schema_type_matches(value, name)) {
                    return Err(bad(format!(
                        "{path}: expected type {}",
                        names.join(" or ")
                    )));
                }
            }
            if let Some(expected) = map.get("const") {
                if value != expected {
                    return Err(bad(format!("{path}: value does not equal the required constant")));
                }
            }
            if let Some(items) = map.get("enum").and_then(Value::as_array) {
                if !items.contains(value) {
                    return Err(bad(format!("{path}: value is not one of the allowed values")));
                }
            }
            if let Some(object) = value.as_object() {
                if let Some(required) = map.get("required").and_then(Value::as_array) {
                    for key in required.iter().filter_map(Value::as_str) {
                        if !object.contains_key(key) {
                            return Err(bad(format!("{path}: missing required property \"{key}\"")));
                        }
                    }
                }
                if let Some(properties) = map.get("properties").and_then(Value::as_object) {
                    for (key, subschema) in properties {
                        if let Some(field) = object.get(key) {
                            validate_against_schema_at(field, subschema, &format!("{path}.{key}"))?;
                        }
                    }
                }
                match map.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        let known: BTreeSet<&str> = map
                            .get("properties")
                            .and_then(Value::as_object)
                            .map(|props| props.keys().map(String::as_str).collect())
                            .unwrap_or_default();
                        if let Some(extra) = object.keys().find(|key| !known.contains(key.as_str())) {
                            return Err(bad(format!(
                                "{path}: additional property \"{extra}\" is not allowed"
                            )));
                        }
                    }
                    Some(subschema @ Value::Object(_)) => {
                        let known: BTreeSet<&str> = map
                            .get("properties")
                            .and_then(Value::as_object)
                            .map(|props| props.keys().map(String::as_str).collect())
                            .unwrap_or_default();
                        for (key, field) in object {
                            if !known.contains(key.as_str()) {
                                validate_against_schema_at(
                                    field,
                                    subschema,
                                    &format!("{path}.{key}"),
                                )?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(items) = value.as_array() {
                if let Some(prefix) = map.get("prefixItems").and_then(Value::as_array) {
                    for (index, subschema) in prefix.iter().enumerate() {
                        if let Some(field) = items.get(index) {
                            validate_against_schema_at(field, subschema, &format!("{path}[{index}]"))?;
                        }
                    }
                }
                match map.get("items") {
                    Some(Value::Array(schemas)) => {
                        for (index, subschema) in schemas.iter().enumerate() {
                            if let Some(field) = items.get(index) {
                                validate_against_schema_at(field, subschema, &format!("{path}[{index}]"))?;
                            }
                        }
                    }
                    Some(subschema @ Value::Object(_)) | Some(subschema @ Value::Bool(_)) => {
                        let start = map
                            .get("prefixItems")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0);
                        for (index, field) in items.iter().enumerate().skip(start) {
                            validate_against_schema_at(field, subschema, &format!("{path}[{index}]"))?;
                        }
                    }
                    _ => {}
                }
                if let Some(min) = map.get("minItems").and_then(Value::as_u64) {
                    if (items.len() as u64) < min {
                        return Err(bad(format!("{path}: array has fewer than {min} items")));
                    }
                }
                if let Some(max) = map.get("maxItems").and_then(Value::as_u64) {
                    if (items.len() as u64) > max {
                        return Err(bad(format!("{path}: array has more than {max} items")));
                    }
                }
            }
            if let Some(text) = value.as_str() {
                let len = text.chars().count() as u64;
                if let Some(min) = map.get("minLength").and_then(Value::as_u64) {
                    if len < min {
                        return Err(bad(format!("{path}: string is shorter than {min} characters")));
                    }
                }
                if let Some(max) = map.get("maxLength").and_then(Value::as_u64) {
                    if len > max {
                        return Err(bad(format!("{path}: string is longer than {max} characters")));
                    }
                }
            }
            if let Some(number) = value.as_f64() {
                if let Some(min) = map.get("minimum").and_then(Value::as_f64) {
                    if number < min {
                        return Err(bad(format!("{path}: number is less than {min}")));
                    }
                }
                if let Some(max) = map.get("maximum").and_then(Value::as_f64) {
                    if number > max {
                        return Err(bad(format!("{path}: number is greater than {max}")));
                    }
                }
                if let Some(min) = map.get("exclusiveMinimum").and_then(Value::as_f64) {
                    if number <= min {
                        return Err(bad(format!("{path}: number is not greater than {min}")));
                    }
                }
                if let Some(max) = map.get("exclusiveMaximum").and_then(Value::as_f64) {
                    if number >= max {
                        return Err(bad(format!("{path}: number is not less than {max}")));
                    }
                }
            }
            for key in ["allOf", "anyOf", "oneOf"] {
                if let Some(schemas) = map.get(key).and_then(Value::as_array) {
                    let mut passed = 0;
                    let mut first_error = None;
                    for subschema in schemas {
                        match validate_against_schema_at(value, subschema, path) {
                            Ok(()) => passed += 1,
                            Err(error) => first_error = Some(error),
                        }
                    }
                    let ok = match key {
                        "allOf" => passed == schemas.len(),
                        "anyOf" => passed >= 1,
                        "oneOf" => passed == 1,
                        _ => unreachable!(),
                    };
                    if !ok {
                        return Err(first_error.unwrap_or_else(|| {
                            bad(format!("{path}: value does not satisfy \"{key}\""))
                        }));
                    }
                }
            }
            if let Some(subschema) = map.get("not") {
                if validate_against_schema_at(value, subschema, path).is_ok() {
                    return Err(bad(format!("{path}: value matches the forbidden \"not\" schema")));
                }
            }
            Ok(())
        }
        _ => Err(bad("A JSON Schema must be an object or a boolean")),
    }
}

/// Validate one gate policy. `producing_role` is the role that produced
/// the gated output, when the policy sits on the producing step itself
/// (a task step): the evaluator role must differ from it (ontology
/// p.23). A standalone gate step has no producing role of its own, so
/// that check does not apply there; the producer separation for a gate
/// waits on `artifact_input` naming a step (slice 3.9).
/// Slice 3.7: `when` is `always`, `conditional` (requires a
/// `condition`), `rule` or `trust` (require a `rule` object describing
/// the operator-set relaxation; the rule is recorded on the run, not
/// evaluated yet). A `runtime` evaluator decides deterministically, so
/// it requires a `condition` to evaluate. A `condition` is allowed only
/// where it is evaluated: `when: conditional`, or a `runtime` evaluator.
/// GitHub Connections slice: a step's `connection_kind` is "github"
/// or absent. A concrete connection id is never declared in a
/// template — the binding picks it at run start.
fn check_connection_kind(kind: &Option<String>) -> Result<()> {
    if let Some(kind) = kind {
        if kind != "github" {
            return Err(bad("connection_kind must be github or absent"));
        }
    }
    Ok(())
}

fn check_gate_policy(policy: &GatePolicy, producing_role: Option<&str>) -> Result<()> {
    if super::delivery::is_delivery(policy)
        && (policy.when != GateWhen::Always
            || !matches!(policy.evaluator, GateEvaluator::Builtin(BuiltinEvaluator::Operator)))
    {
        return Err(bad("Verified delivery requires an unconditional operator gate"));
    }
    match policy.when {
        GateWhen::Always => {}
        GateWhen::Conditional => {
            if policy.condition.is_none() {
                return Err(bad(
                    "gate_policy.when is \"conditional\" but no gate_policy.condition is given",
                ));
            }
        }
        GateWhen::Rule | GateWhen::Trust => {
            let name = match policy.when {
                GateWhen::Rule => "rule",
                _ => "trust",
            };
            match &policy.rule {
                Some(Value::Object(rule))
                    if rule.get("kind").and_then(Value::as_str).is_some_and(|k| !k.trim().is_empty()) => {}
                _ => {
                    return Err(bad(format!(
                        "gate_policy.when is \"{name}\" but no gate_policy.rule object with a nonempty kind is given; the rule is recorded on the run and evaluated at the gate"
                    )));
                }
            }
            if policy.condition.is_some() {
                return Err(bad(
                    "gate_policy.condition does not apply to a rule/trust gate; the rule carries the relaxation",
                ));
            }
            // GatePolicy end-to-end (C1): a rule gate's rule is the
            // relaxation it is evaluated by at the gate — the only
            // kind is `relax_after_approvals {n}` with an integer
            // `n >= 1`. Any other rule kind is a definition error:
            // it must never fall through to an open human gate
            // pretending to be a rule gate.
            if policy.when == GateWhen::Rule {
                let rule = policy.rule.as_ref().expect("a rule gate has a rule object");
                if rule.get("kind").and_then(Value::as_str) != Some("relax_after_approvals") {
                    return Err(bad(
                        "gate_policy.when is \"rule\" but gate_policy.rule.kind is not \"relax_after_approvals\"; a rule gate relaxes only after N approvals",
                    ));
                }
                match rule.get("n").and_then(Value::as_i64) {
                    Some(n) if n >= 1 => {}
                    _ => {
                        return Err(bad(
                            "gate_policy.when is \"rule\" but gate_policy.rule.n is not an integer >= 1",
                        ));
                    }
                }
            }
            // Trust-relaxation auto-send slice: a trust gate's rule is
            // the auto-send declaration — the action kinds the gate
            // may auto-approve, each of which the covering trust
            // grant must name explicitly. A trust gate with any other
            // rule kind, or without action kinds, is a definition
            // error: it must never fall through to an open human gate
            // pretending to be a trust gate, nor auto-send on a rule
            // the grant model does not understand.
            if policy.when == GateWhen::Trust {
                let rule = policy.rule.as_ref().expect("a trust gate has a rule object");
                if rule.get("kind").and_then(Value::as_str) != Some("auto_send") {
                    return Err(bad(
                        "gate_policy.when is \"trust\" but gate_policy.rule.kind is not \"auto_send\"; a trust gate auto-sends only under a trust grant",
                    ));
                }
                let kinds = match rule.get("action_kinds").and_then(Value::as_array) {
                    Some(kinds) if !kinds.is_empty() => kinds,
                    _ => {
                        return Err(bad(
                            "gate_policy.when is \"trust\" but no gate_policy.rule.action_kinds list is given; a trust gate must name the action kinds it may auto-send",
                        ));
                    }
                };
                for item in kinds {
                    let kind = item.as_str().ok_or_else(|| {
                        bad("gate_policy.rule.action_kinds entries must be action kind strings")
                    })?;
                    if !AUTO_SEND_ACTION_KINDS.contains(&kind) {
                        return Err(bad(format!(
                            "Unknown auto-send action kind \"{kind}\"; known kinds are {}",
                            AUTO_SEND_ACTION_KINDS.join(", ")
                        )));
                    }
                }
            }
        }
    }
    if let Some(condition) = &policy.condition {
        if policy.when != GateWhen::Conditional
            && !matches!(policy.evaluator, GateEvaluator::Builtin(BuiltinEvaluator::Runtime))
        {
            return Err(bad(
                "gate_policy.condition applies only to a conditional gate or a runtime evaluator",
            ));
        }
        check_gate_condition(condition)?;
    }
    if matches!(policy.evaluator, GateEvaluator::Builtin(BuiltinEvaluator::Runtime))
        && policy.condition.is_none()
    {
        return Err(bad(
            "gate_policy.evaluator is \"runtime\" but no gate_policy.condition is given for the runtime to evaluate",
        ));
    }
    if let GateEvaluator::ReviewerRole { role } = &policy.evaluator {
        nonempty(role, "gate_policy.evaluator.role")?;
    }
    if let Some(producer) = producing_role {
        if policy.evaluator.evaluator_role() == Some(producer) {
            return Err(bad(
                "The producing role cannot also hold the evaluator role on the same step",
            ));
        }
    }
    if let Some(targets) = &policy.route_back_to {
        if targets.iter().any(|target| target.trim().is_empty()) {
            return Err(bad("gate_policy.route_back_to entries must be nonempty step keys"));
        }
    }
    Ok(())
}

/// Validate one gate condition: at least one term, every term with a
/// well-formed field and exactly one operator.
fn check_gate_condition(condition: &GateCondition) -> Result<()> {
    if condition.all.is_empty() && condition.any.is_empty() {
        return Err(bad("gate_policy.condition needs at least one term"));
    }
    for term in condition.all.iter().chain(condition.any.iter()) {
        let field = term.field.trim();
        if field.is_empty() || field.chars().any(char::is_control) {
            return Err(bad("gate_policy.condition field must be a nonempty dot path"));
        }
        if !(field.starts_with("inputs.") || field.starts_with("steps.")) {
            return Err(bad(
                "gate_policy.condition field must start with \"inputs.\" or \"steps.\"",
            ));
        }
        if field.split('.').any(|segment| segment.trim().is_empty()) {
            return Err(bad(
                "gate_policy.condition field must be nonempty dot-separated segments",
            ));
        }
        let operators = [
            term.equals.is_some(),
            term.not_equals.is_some(),
            term.contains.is_some(),
            term.greater_than.is_some(),
            term.less_than.is_some(),
        ];
        if operators.iter().filter(|present| **present).count() != 1 {
            return Err(bad(
                "A gate condition term needs exactly one of equals, not_equals, contains, greater_than or less_than",
            ));
        }
    }
    Ok(())
}

/// Validate every gate condition's `steps.<key>` reference against the
/// flattened definition: a condition may only read a step that exists.
/// `inputs.<path>` references cannot be checked statically (run inputs
/// arrive at run start); a missing input field simply does not hold.
fn check_gate_conditions(steps: &[WorkflowStep], definitions: &BTreeMap<&str, &WorkflowStep>) -> Result<()> {
    fn walk(steps: &[WorkflowStep], definitions: &BTreeMap<&str, &WorkflowStep>) -> Result<()> {
        for step in steps {
            let policy = match &step.kind {
                StepKind::Gate { gate_policy, .. } | StepKind::Task { gate_policy, .. } => gate_policy,
                _ => &None,
            };
            if let Some(policy) = policy {
                if let Some(condition) = &policy.condition {
                    for term in condition.all.iter().chain(condition.any.iter()) {
                        if let Some(rest) = term.field.strip_prefix("steps.") {
                            let key = rest.split('.').next().unwrap_or("");
                            if !definitions.contains_key(key) {
                                return Err(bad(format!(
                                    "gate_policy.condition field \"{}\" names step {key}, which is not in this workflow",
                                    term.field
                                )));
                            }
                        }
                    }
                }
            }
            match &step.kind {
                StepKind::Parallel { steps } => walk(steps, definitions)?,
                StepKind::Loop { body_steps, .. } => walk(body_steps, definitions)?,
                _ => {}
            }
        }
        Ok(())
    }
    walk(steps, definitions)
}

/// Validate one split branch definition: the role name, the optional
/// brief templates, the typed I/O schemas, and an override retry limit.
fn check_branch_def(def: &BranchDef) -> Result<()> {
    if def.role.trim().is_empty()
        || def.role.len() > 128
        || def.role.chars().any(char::is_control)
    {
        return Err(bad(
            "branch role must be 1..=128 characters without control characters",
        ));
    }
    if let Some(requirement) = &def.role_requirement {
        requirement.validate()?;
    }
    for (field, value) in [
        ("title", &def.title),
        ("brief", &def.brief),
        ("done_when", &def.done_when),
    ] {
        if let Some(text) = value {
            nonempty(text, &format!("branch {field}"))?;
        }
    }
    for schema in [&def.input_schema, &def.output_schema].into_iter().flatten() {
        validate_json_schema(schema)?;
    }
    if def.retry_limit.is_some_and(|limit| limit > 10) {
        return Err(bad("branch retry_limit must be 0..=10"));
    }
    Ok(())
}

/// Validate a loop's `until`: at least one condition, every condition
/// naming a body step with exactly one operator and a well-formed path.
fn check_loop_until(until: &LoopUntil, body_steps: &[WorkflowStep]) -> Result<()> {
    if until.all.is_empty() && until.any.is_empty() {
        return Err(bad("loop until needs at least one condition"));
    }
    let body_keys: BTreeSet<&str> =
        body_steps.iter().map(|step| step.key.as_str()).collect();
    for condition in until.all.iter().chain(until.any.iter()) {
        if !body_keys.contains(condition.step.as_str()) {
            return Err(bad(format!(
                "loop until names step {}, which is not in the loop body",
                condition.step
            )));
        }
        if let Some(path) = &condition.path {
            if path.trim().is_empty()
                || path.split('.').any(|segment| segment.trim().is_empty())
            {
                return Err(bad(
                    "loop until path must be nonempty dot-separated segments",
                ));
            }
        }
        let operators = [
            condition.equals.is_some(),
            condition.not_equals.is_some(),
            condition.contains.is_some(),
        ];
        if operators.iter().filter(|present| **present).count() != 1 {
            return Err(bad(
                "A loop until condition needs exactly one of equals, not_equals or contains",
            ));
        }
    }
    Ok(())
}

fn normalize_steps(
    c: &Connection,
    steps: &mut [WorkflowStep],
    inherited: &[String],
    graph: &mut Graph,
    version: u32,
) -> Result<()> {
    if steps.is_empty() {
        return Err(bad("A workflow or parallel group must contain steps"));
    }
    for step in steps {
        if step.key.is_empty()
            || step.key.len() > 48
            || !step
                .key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(bad("Step keys must match [a-z0-9_-]{1..48}"));
        }
        // Slice 3.4: version 1 is the shipped kinds, accepted as stored;
        // version 2 is the typed schema. A version 1 definition may not
        // use the new kinds or fields, and a version 2 definition may not
        // use `mission` with a named agent — new definitions use `task`
        // with a role.
        if version == 1 {
            if matches!(step.kind, StepKind::Task { .. }) {
                return Err(bad(
                    "Step kind \"task\" requires workflow version 2; version 1 uses \"mission\" with a named agent",
                ));
            }
            if matches!(step.kind, StepKind::Loop { .. } | StepKind::Split { .. } | StepKind::Join { .. } | StepKind::Wait { .. }) {
                return Err(bad(
                    "Loop, split, join and wait steps require workflow version 2",
                ));
            }
            if matches!(step.kind, StepKind::HumanTask { .. }) {
                return Err(bad(
                    "Step kind \"human_task\" requires workflow version 2",
                ));
            }
            if step.input_schema.is_some() || step.output_schema.is_some() {
                return Err(bad(
                    "Step input_schema/output_schema require workflow version 2",
                ));
            }
            if matches!(&step.kind, StepKind::Gate { gate_policy: Some(_), .. }) {
                return Err(bad(
                    "Gate gate_policy requires workflow version 2; version 1 uses send_back_targets",
                ));
            }
        } else if matches!(step.kind, StepKind::Mission { .. }) {
            return Err(bad(
                "Step kind \"mission\" is version 1; version 2 uses kind \"task\" with a role",
            ));
        }
        if let Some(name) = &step.name {
            if name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                return Err(bad("Step name must be 1..=128 characters without control characters"));
            }
        }
        if let Some(limit) = step.retry_limit {
            if limit > 10 {
                return Err(bad("retry_limit must be 0..=10"));
            }
            // Slice 3.6: retrying a control step is undefined — a loop
            // re-enters by iterating, a split by re-fanning out, a join
            // by re-evaluating, a wait by re-subscribing — so the limit
            // stays with the executing steps, as with gates and joins.
            if matches!(step.kind, StepKind::Gate { .. } | StepKind::Parallel { .. }
                | StepKind::Loop { .. } | StepKind::Split { .. } | StepKind::Join { .. } | StepKind::Wait { .. }
                | StepKind::HumanTask { .. }) {
                return Err(bad("retry_limit applies only to task, mission and script steps"));
            }
        }
        if let Some(compensation) = &step.compensation {
            nonempty(&compensation.action, "compensation.action")?;
        }
        for schema in [step.input_schema.as_ref(), step.output_schema.as_ref()]
            .into_iter()
            .flatten()
        {
            validate_json_schema(schema)?;
        }
        step.depends_on.extend_from_slice(inherited);
        match &mut step.kind {
            StepKind::Script { command, args, timeout_seconds, cwd_subdir, external_effect, .. } => {
                if let Some(kind) = external_effect {
                    if !super::connections::IRREVERSIBLE_AUTO_SEND_ACTION_KINDS.contains(&kind.as_str()) {
                        return Err(bad(format!(
                            "script external_effect must name an irreversible action kind ({}); got \"{kind}\"",
                            super::connections::IRREVERSIBLE_AUTO_SEND_ACTION_KINDS.join(", ")
                        )));
                    }
                }
                if !local_absolute(Path::new(command)) || command.contains('\0')
                    || args.iter().any(|s| s.contains('\0')) {
                    return Err(bad("Scripts require an absolute local executable path and literal argv"));
                }
                #[cfg(windows)]
                if !Path::new(command).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
                    return Err(bad("Use a native .exe with explicit arguments"));
                }
                if !(1..=1800).contains(timeout_seconds) { return Err(bad("Script timeout must be 1..=1800 seconds")); }
                if cwd_subdir.as_ref().is_some_and(|s| s.split(['/', '\\']).any(|p|
                    p.is_empty() || p.ends_with(['.', ' ']) || p.contains([':', '\0']) || p.chars().any(char::is_control))) {
                    return Err(bad("cwd_subdir must contain only relative directory names"));
                }
            }
            StepKind::Mission {
                agent,
                title,
                brief,
                done_when,
                connection_kind,
                permissions,
                isolation,
                stance, extra_addons, model, tool, ..
            } => {
                check_connection_kind(connection_kind)?;
                let resolved = Store::agent_in(c, agent).map_err(|e| {
                    if e.status == 404 || e.status == 409 {
                        bad(e.message)
                    } else {
                        e
                    }
                })?;
                if resolved.archived || resolved.is_assistant() {
                    return Err(bad("Workflows require active non-assistant agents"));
                }
                Store::composed_agent_in(c, &resolved, stance.as_deref(), extra_addons)?;
                if let Some(tool) = tool { check_tool(tool)?; }
                parse_model_spec_with(model.as_deref(), &Store::tier_names_in(c))?;
                *agent = resolved.id;
                nonempty(title, "title")?;
                nonempty(brief, "brief")?;
                nonempty(done_when, "done_when")?;
                *title = title.trim().to_owned();
                *done_when = done_when.trim().to_owned();
                if let Some(permissions) = permissions {
                    check_permissions(permissions)?;
                }
                if isolation.as_deref().is_some_and(|s| s != "worktree") {
                    return Err(bad("isolation must be worktree"));
                }
            }
            StepKind::Task {
                role,
                role_requirement,
                title,
                brief,
                done_when,
                connection_kind,
                permissions,
                isolation,
                model,
                tool,
                gate_policy,
                constraints,
                ..
            } => {
                check_connection_kind(connection_kind)?;
                // A role is a free-text requirement, not a named agent:
                // it resolves to an agent at run start (slice 3.10), so
                // definition time checks only the name itself. The agent
                // overlays are checked the same way as for a mission,
                // except the agent-dependent composition check, which
                // waits for the binding at materialisation.
                if role.trim().is_empty() || role.len() > 128 || role.chars().any(char::is_control) {
                    return Err(bad("role must be 1..=128 characters without control characters"));
                }
                *role = role.trim().to_owned();
                if let Some(requirement) = role_requirement {
                    requirement.validate()?;
                }
                nonempty(title, "title")?;
                nonempty(brief, "brief")?;
                nonempty(done_when, "done_when")?;
                *title = title.trim().to_owned();
                *done_when = done_when.trim().to_owned();
                if let Some(permissions) = permissions {
                    check_permissions(permissions)?;
                }
                if isolation.as_deref().is_some_and(|s| s != "worktree") {
                    return Err(bad("isolation must be worktree"));
                }
                if let Some(tool) = tool { check_tool(tool)?; }
                parse_model_spec_with(model.as_deref(), &Store::tier_names_in(c))?;
                if let Some(policy) = gate_policy {
                    check_gate_policy(policy, Some(role))?;
                    if let Some(targets) = &mut policy.route_back_to {
                        targets.sort();
                        targets.dedup();
                    }
                }
                if let Some(constraints) = constraints {
                    if let Some(target) = &constraints.not_same_agent_as {
                        if target.trim().is_empty() {
                            return Err(bad("constraints.not_same_agent_as must be a nonempty step key"));
                        }
                    }
                }
            }
            StepKind::Gate {
                prompt,
                send_back_targets,
                gate_policy,
                artifact_input,
                ..
            } => {
                nonempty(prompt, "prompt")?;
                send_back_targets.sort();
                send_back_targets.dedup();
                if let Some(policy) = gate_policy {
                    check_gate_policy(policy, None)?;
                    if let Some(targets) = &mut policy.route_back_to {
                        targets.sort();
                        targets.dedup();
                        // The deprecated alias and the policy restatement
                        // must agree when both are given; the policy wins
                        // only by being the same list.
                        if !send_back_targets.is_empty() && send_back_targets != targets {
                            return Err(bad(
                                "gate_policy.route_back_to disagrees with send_back_targets; restate one list",
                            ));
                        }
                    }
                }
                if let Some(input) = artifact_input {
                    nonempty(input, "artifact_input")?;
                    *artifact_input = Some(input.trim().to_owned());
                }
            }
            StepKind::HumanTask {
                title,
                brief,
                done_when,
                assignee,
                due_after_seconds,
                on_overdue,
            } => {
                nonempty(title, "title")?;
                nonempty(brief, "brief")?;
                nonempty(done_when, "done_when")?;
                *title = title.trim().to_owned();
                *done_when = done_when.trim().to_owned();
                if let Some(assignee) = assignee {
                    *assignee = crate::auth::validate_person_name(assignee)?;
                }
                // A due date is relative to assignment, so it is bounded
                // to a year; an absolute date belongs in the task, not
                // the reusable definition.
                if let Some(seconds) = due_after_seconds {
                    if !matches!(seconds, 0..=31_536_000) {
                        return Err(bad(
                            "due_after_seconds must be 0..=31536000 (one year)",
                        ));
                    }
                }
                if on_overdue.is_none() {
                    *on_overdue = Some(HumanTaskOverdue::Remind);
                }
            }
            StepKind::Loop {
                body_steps,
                until,
                max_iterations,
                feedback_input,
            } => {
                if body_steps.is_empty() {
                    return Err(bad("A loop body must contain steps"));
                }
                if !matches!(max_iterations, 1..=1000) {
                    return Err(bad("max_iterations must be 1..=1000"));
                }
                if let Some(label) = feedback_input {
                    if label.trim().is_empty()
                        || label.len() > 128
                        || label.chars().any(char::is_control)
                    {
                        return Err(bad(
                            "feedback_input must be 1..=128 characters without control characters",
                        ));
                    }
                }
                // Control steps do not nest: a body holds executing
                // steps and gates only. A nested loop, split, join or
                // wait (or a parallel group, whose children the engine
                // drives top-level) would need its own iteration state,
                // which this slice does not track.
                for body in body_steps.iter() {
                    if !matches!(
                        body.kind,
                        StepKind::Task { .. }
                            | StepKind::Mission { .. }
                            | StepKind::Script { .. }
                            | StepKind::Gate { .. }
                            | StepKind::HumanTask { .. }
                    ) {
                        return Err(bad(
                            "A loop body may hold task, mission, script, gate and human_task steps only",
                        ));
                    }
                }
                // A body step may only depend on steps in the same body:
                // a dependency on a step outside the loop would make the
                // engine wait for work that runs after the loop.
                let body_keys: BTreeSet<&str> =
                    body_steps.iter().map(|s| s.key.as_str()).collect();
                for body in body_steps.iter() {
                    if body
                        .depends_on
                        .iter()
                        .any(|dep| !body_keys.contains(dep.as_str()))
                    {
                        return Err(bad(
                            "A loop body step may only depend on steps in the same body",
                        ));
                    }
                }
                check_loop_until(until, body_steps)?;
                // Body steps inherit the loop's prerequisites (like
                // parallel children), so their placeholders may name
                // upstream steps and the engine waits for them only
                // through the loop node.
                let entry = step.depends_on.clone();
                normalize_steps(c, body_steps, &entry, graph, version)?;
            }
            StepKind::Split {
                fan_out_source,
                cardinality,
                branch,
                branches,
                isolation,
                ..
            } => {
                if fan_out_source.is_some() == cardinality.is_some() {
                    return Err(bad(
                        "A split needs exactly one of fan_out_source or cardinality",
                    ));
                }
                if let Some(source) = fan_out_source {
                    nonempty(source, "fan_out_source")?;
                }
                if let Some(count) = cardinality {
                    if !matches!(count, 1..=100) {
                        return Err(bad("cardinality must be 1..=100"));
                    }
                }
                let homogeneous = branch.is_some();
                let heterogeneous = !branches.is_empty();
                if homogeneous == heterogeneous {
                    return Err(bad(
                        "A split needs exactly one of branch or branches",
                    ));
                }
                if branches.len() > 100 {
                    return Err(bad("branches must hold at most 100 branch definitions"));
                }
                for def in branch.iter().chain(branches.iter()) {
                    check_branch_def(def)?;
                }
                if isolation.as_deref().is_some_and(|s| s != "worktree") {
                    return Err(bad("isolation must be worktree"));
                }
            }
            StepKind::Join { result_schema, .. } => {
                if let Some(schema) = result_schema {
                    validate_json_schema(schema)?;
                }
            }
            StepKind::Wait {
                event_key,
                correlation_key,
                timeout_seconds,
                on_timeout,
                route_back_to,
            } => {
                nonempty(event_key, "event_key")?;
                if event_key.len() > 128 || event_key.chars().any(char::is_control) {
                    return Err(bad(
                        "event_key must be 1..=128 characters without control characters",
                    ));
                }
                if let Some(key) = correlation_key {
                    nonempty(key, "correlation_key")?;
                }
                if let Some(seconds) = timeout_seconds {
                    if !matches!(seconds, 1..=2_592_000) {
                        return Err(bad("timeout_seconds must be 1..=2592000"));
                    }
                }
                if let Some(WaitTimeout::Route(target)) = on_timeout {
                    if target.trim().is_empty() {
                        return Err(bad(
                            "on_timeout route target must be a nonempty step key",
                        ));
                    }
                }
                if let Some(targets) = route_back_to {
                    if targets.iter().any(|target| target.trim().is_empty()) {
                        return Err(bad(
                            "route_back_to entries must be nonempty step keys",
                        ));
                    }
                    targets.sort();
                    targets.dedup();
                }
            }
            StepKind::Parallel { steps } => {
                // Slice 3.6: control steps live at the top level of a
                // workflow; a parallel group cannot hold a loop, split,
                // join or wait (their iteration and branch state is
                // tracked per top-level step, not per group member).
                for child in steps.iter() {
                    if matches!(child.kind, StepKind::Loop { .. } | StepKind::Split { .. } | StepKind::Join { .. } | StepKind::Wait { .. }) {
                        return Err(bad(
                            "Loop, split, join and wait steps live at the top level of a workflow; they may not nest inside a parallel group",
                        ));
                    }
                }
                let children: BTreeSet<_> = steps.iter().map(|s| s.key.clone()).collect();
                // A group is its join node. Only its external prerequisites flow to children;
                // retaining child edges here makes persisted normalization idempotent.
                let entry: Vec<_> = step
                    .depends_on
                    .iter()
                    .filter(|key| !children.contains(*key))
                    .cloned()
                    .collect();
                normalize_steps(c, steps, &entry, graph, version)?;
                step.depends_on.extend(children);
            }
        }
        if let StepKind::Script { routes, default_route, .. }
            | StepKind::Mission { routes, default_route, .. }
            | StepKind::Task { routes, default_route, .. }
            | StepKind::Gate { routes, default_route, .. } = &mut step.kind {
            for targets in routes.values_mut().chain([default_route]) {
                targets.sort();
                targets.dedup();
            }
        }
        step.depends_on.sort();
        step.depends_on.dedup();
        if graph
            .insert(step.key.clone(), step.depends_on.iter().cloned().collect())
            .is_some()
        {
            return Err(bad(format!("Duplicate step key {}", step.key)));
        }
    }
    Ok(())
}

fn upstream_steps(graph: &Graph) -> Result<Graph> {
    let mut remaining = BTreeMap::new();
    let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, deps) in graph {
        remaining.insert(key.as_str(), deps.len());
        for dep in deps {
            if !graph.contains_key(dep) {
                return Err(bad(format!("Step {key} depends on unknown step {dep}")));
            }
            successors.entry(dep).or_default().push(key);
        }
    }
    let mut ready: VecDeque<_> = remaining
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(key, _)| *key)
        .collect();
    let mut ancestors: Graph = BTreeMap::new();
    while let Some(key) = ready.pop_front() {
        let mut upstream = graph[key].clone();
        for dep in &graph[key] {
            upstream.extend(ancestors[dep].iter().cloned());
        }
        ancestors.insert(key.to_owned(), upstream);
        if let Some(next) = successors.get(key) {
            for next in next {
                let count = remaining.get_mut(next).expect("known successor");
                *count -= 1;
                if *count == 0 {
                    ready.push_back(next);
                }
            }
        }
    }
    if ancestors.len() != graph.len() {
        return Err(bad("Workflow dependencies contain a cycle"));
    }
    Ok(ancestors)
}

fn validate_placeholders(text: &str, upstream: &BTreeSet<String>) -> Result<()> {
    let mut rest = text;
    while let Some((_, tail)) = rest.split_once("{{steps.") {
        let (reference, tail) = tail
            .split_once("}}")
            .ok_or_else(|| bad("Unclosed step placeholder"))?;
        let valid = reference.split_once('.').is_some_and(|(key, field)| {
            upstream.contains(key) && ["summary", "mission_code", "status"].contains(&field)
        });
        if !valid {
            return Err(bad(format!(
                "Invalid or non-upstream step placeholder: {reference}"
            )));
        }
        rest = tail;
    }
    Ok(())
}

/// Why a route on `router` cannot release `target`, given the target's `depends_on`.
/// A route releases immediate successors only, never the router's own enclosing group.
pub(crate) fn route_target_issue<'a>(
    router: &str,
    target: &str,
    mut depends_on: impl Iterator<Item = &'a String>,
    members: &BTreeMap<String, BTreeSet<String>>,
) -> Option<&'static str> {
    if members.get(target).is_some_and(|m| m.contains(router)) {
        return Some("it is a group enclosing the routing step");
    }
    (!depends_on.any(|d| d == router)).then_some("it is not an immediate successor of the routing step")
}

fn validate_references(
    steps: &[WorkflowStep],
    ancestors: &Graph,
    graph: &Graph,
    members: &Graph,
    definitions: &BTreeMap<&str, &WorkflowStep>,
) -> Result<()> {
    for step in steps {
        let upstream = &ancestors[&step.key];
        if let Some((routes, default_route)) = step.kind.routing() {
            let successor = |t: &String|
                route_target_issue(&step.key, t, graph.get(t).into_iter().flatten(), members).is_none();
            for (label, targets) in routes {
                if label.trim().is_empty() || label.len() > 128 || label.chars().any(char::is_control) {
                    return Err(bad("Route labels must be 1..=128 bytes (UTF-8) without control characters"));
                }
                if targets.is_empty() || !targets.iter().all(successor) {
                    return Err(bad("Each route must name immediate successors of its step"));
                }
            }
            if !default_route.iter().all(successor) {
                return Err(bad("default_route must name immediate successors of its step"));
            }
        }
        match &step.kind {
            StepKind::Script { .. } => {}
            StepKind::Mission {
                title,
                brief,
                done_when,
                ..
            }
            | StepKind::Task {
                title,
                brief,
                done_when,
                ..
            }
            | StepKind::HumanTask {
                title,
                brief,
                done_when,
                ..
            } => {
                for text in [title, brief, done_when] {
                    validate_placeholders(text, upstream)?;
                }
                if let StepKind::Task { gate_policy, constraints, .. } = &step.kind {
                    if let Some(policy) = gate_policy {
                        if let Some(targets) = &policy.route_back_to {
                            if targets.iter().any(|key| !upstream.contains(key)) {
                                return Err(bad(
                                    "Task gate_policy.route_back_to targets must be strict upstream ancestors",
                                ));
                            }
                        }
                    }
                    if let Some(target) = constraints
                        .as_ref()
                        .and_then(|constraints| constraints.not_same_agent_as.as_deref())
                    {
                        let other = definitions.get(target).ok_or_else(|| {
                            bad(format!(
                                "constraints.not_same_agent_as names unknown step {target}"
                            ))
                        })?;
                        if !matches!(other.kind, StepKind::Mission { .. } | StepKind::Task { .. }) {
                            return Err(bad(
                                "constraints.not_same_agent_as must name a mission or task step",
                            ));
                        }
                        // Statically bound to the same agent or role: the
                        // constraint is unsatisfiable by construction.
                        // Cross-kind pairs bind at run time (slice 3.10).
                        let same = match (&step.kind, &other.kind) {
                            (
                                StepKind::Mission { agent: a, .. },
                                StepKind::Mission { agent: b, .. },
                            ) => a == b,
                            (
                                StepKind::Task { role: a, .. },
                                StepKind::Task { role: b, .. },
                            ) => a == b,
                            _ => false,
                        };
                        if same {
                            return Err(bad(
                                "constraints.not_same_agent_as names a step bound to the same agent or role",
                            ));
                        }
                    }
                }
            }
            StepKind::Parallel { steps } => {
                validate_references(steps, ancestors, graph, members, definitions)?
            }
            StepKind::Loop { body_steps, .. } => {
                validate_references(body_steps, ancestors, graph, members, definitions)?
            }
            StepKind::Split {
                fan_out_source,
                branch,
                branches,
                ..
            } => {
                // The fan-out source and the branch briefs render with
                // the split's upstream outputs, so their step
                // placeholders must name strict upstream ancestors.
                if let Some(source) = fan_out_source {
                    validate_placeholders(source, upstream)?;
                }
                for def in branch.iter().chain(branches.iter()) {
                    for text in [&def.title, &def.brief, &def.done_when]
                        .into_iter()
                        .flatten()
                    {
                        validate_placeholders(text, upstream)?;
                    }
                }
            }
            StepKind::Join { .. } => {}
            StepKind::Wait {
                correlation_key,
                on_timeout,
                route_back_to,
                ..
            } => {
                if let Some(key) = correlation_key {
                    validate_placeholders(key, upstream)?;
                }
                // A timeout may route back to a strict upstream ancestor
                // (like a gate) or forward to a declared immediate
                // successor (like a route); any other step is not a
                // timeout destination.
                let is_successor = |target: &str| {
                    graph
                        .get(target)
                        .is_some_and(|deps| deps.contains(&step.key))
                        && route_target_issue(&step.key, target, graph.get(target).into_iter().flatten(), members).is_none()
                };
                if let Some(targets) = route_back_to {
                    for target in targets {
                        if !definitions.contains_key(target.as_str()) {
                            return Err(bad(format!(
                                "Wait route_back_to names unknown step {target}"
                            )));
                        }
                        if !upstream.contains(target) && !is_successor(target) {
                            return Err(bad(
                                "Wait route_back_to targets must be strict upstream ancestors or immediate successors of the wait",
                            ));
                        }
                    }
                }
                if let Some(WaitTimeout::Route(target)) = on_timeout {
                    if !definitions.contains_key(target.as_str()) {
                        return Err(bad(format!(
                            "Wait on_timeout route names unknown step {target}"
                        )));
                    }
                    let allowed = route_back_to
                        .as_ref()
                        .is_some_and(|targets| targets.iter().any(|t| t == target))
                        || is_successor(target);
                    if !allowed {
                        return Err(bad(
                            "Wait on_timeout route target must be in route_back_to or be an immediate successor of the wait",
                        ));
                    }
                }
            }
            StepKind::Gate {
                prompt,
                ..
            } => {
                validate_placeholders(prompt, upstream)?;
                let targets = step.kind.gate_route_back_to().unwrap_or(&[]);
                if targets.iter().any(|key| !upstream.contains(key)) {
                    return Err(bad(
                        "Gate send-back targets must be strict upstream ancestors",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Every split is joined by exactly one join, and every join depends
/// on exactly one split (slice 3.6): without a join the branch
/// outcomes have no owner, and a join that names no split (or two)
/// cannot know which branches to verify.
fn check_split_join_pairing(definitions: &BTreeMap<&str, &WorkflowStep>) -> Result<()> {
    let mut joins_of_split: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for step in definitions.values() {
        if let StepKind::Join { .. } = step.kind {
            let splits: Vec<&String> = step
                .depends_on
                .iter()
                .filter(|dep| {
                    definitions
                        .get(dep.as_str())
                        .is_some_and(|other| matches!(other.kind, StepKind::Split { .. }))
                })
                .collect();
            if splits.len() != 1 {
                return Err(bad(format!(
                    "Join {} must depend on exactly one split step",
                    step.key
                )));
            }
            joins_of_split
                .entry(splits[0])
                .or_default()
                .push(&step.key);
        }
    }
    for step in definitions.values() {
        if let StepKind::Split { .. } = step.kind {
            match joins_of_split.get(step.key.as_str()).map(Vec::len) {
                Some(1) => {}
                Some(n) => {
                    return Err(bad(format!(
                        "Split {} is joined by {n} joins; exactly one join may depend on a split",
                        step.key
                    )))
                }
                None => {
                    return Err(bad(format!(
                        "Split {} has no join depending on it; every split needs exactly one join",
                        step.key
                    )))
                }
            }
        }
    }
    Ok(())
}

/// Every step in a definition, nested parallel children and loop body
/// steps included, by key.
/// Slice 3.7: find one step by key anywhere in a definition, including
/// parallel groups and loop bodies.
pub(crate) fn find_step<'a>(steps: &'a [WorkflowStep], key: &str) -> Option<&'a WorkflowStep> {
    for step in steps {
        if step.key == key {
            return Some(step);
        }
        let nested = match &step.kind {
            StepKind::Parallel { steps } => find_step(steps, key),
            StepKind::Loop { body_steps, .. } => find_step(body_steps, key),
            _ => None,
        };
        if nested.is_some() {
            return nested;
        }
    }
    None
}

fn all_steps<'a>(steps: &'a [WorkflowStep], out: &mut BTreeMap<&'a str, &'a WorkflowStep>) {
    for step in steps {
        out.insert(&step.key, step);
        if let StepKind::Parallel { steps } = &step.kind {
            all_steps(steps, out);
        }
        if let StepKind::Loop { body_steps, .. } = &step.kind {
            all_steps(body_steps, out);
        }
    }
}

/// Every loop body step key, mapped to its enclosing loop key.
/// Control steps do not nest, so one level is enough; the recursion
/// into parallel groups is defensive (a group cannot hold a loop, but
/// its children are still visited for the map).
pub(crate) fn loop_body_parents(steps: &[WorkflowStep], out: &mut BTreeMap<String, String>) {
    for step in steps {
        match &step.kind {
            StepKind::Loop { body_steps, .. } => {
                for body in body_steps {
                    out.insert(body.key.clone(), step.key.clone());
                }
                loop_body_parents(body_steps, out);
            }
            StepKind::Parallel { steps } => loop_body_parents(steps, out),
            _ => {}
        }
    }
}

pub fn validate_workflow_def(c: &Connection, def: &Value) -> Result<WorkflowDef> {
    let mut def: WorkflowDef = serde_json::from_value(def.clone())?;
    if def.max_attempts.is_some_and(|n| !(1..=50).contains(&n)) {
        return Err(bad("max_attempts must be 1..=50"));
    }
    if def.version.is_some_and(|v| v != 1 && v != 2) {
        return Err(bad("version must be 1 or 2"));
    }
    if def.version() == 1 && def.input_schema.is_some() {
        return Err(bad("Workflow input_schema requires workflow version 2"));
    }
    if let Some(schema) = &def.input_schema {
        validate_json_schema(schema)?;
    }
    let version = def.version();
    let mut graph = Graph::new();
    normalize_steps(c, &mut def.steps, &[], &mut graph, version)?;
    let ancestors = upstream_steps(&graph)?;
    let mut members = Graph::new();
    group_members(&def.steps, &mut members);
    let mut definitions = BTreeMap::new();
    all_steps(&def.steps, &mut definitions);
    validate_references(&def.steps, &ancestors, &graph, &members, &definitions)?;
    check_split_join_pairing(&definitions)?;
    check_gate_conditions(&def.steps, &definitions)?;
    Ok(def)
}

/// Every parallel group's nested member keys, by persisted step identity.
pub(crate) fn group_members(steps: &[WorkflowStep], out: &mut BTreeMap<String, BTreeSet<String>>) {
    for step in steps {
        if let StepKind::Parallel { steps } = &step.kind {
            group_members(steps, out);
            let mut all = BTreeSet::new();
            for child in steps {
                all.insert(child.key.clone());
                all.extend(out.get(&child.key).into_iter().flatten().cloned());
            }
            out.insert(step.key.clone(), all);
        }
    }
}

const WORKFLOW_COLS: &str =
    "id,name,description,definition,revision,archived,created_at,updated_at";
const EDITABLE: &[&str] = &["name", "description", "definition"];

fn check_fields(value: &Value) -> Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| bad("Workflow input must be an object"))?;
    if let Some(key) = object.keys().find(|k| !EDITABLE.contains(&k.as_str())) {
        return Err(bad(format!("{key} is not an editable workflow field")));
    }
    Ok(())
}

fn workflow_text(value: &Value, field: &str) -> Result<String> {
    let text = value
        .as_str()
        .ok_or_else(|| bad(format!("{field} must be a string")))?;
    if field == "name" {
        nonempty(text, field)?;
    }
    Ok(text.trim().to_owned())
}

fn workflow_row(r: &rusqlite::Row) -> rusqlite::Result<WorkflowRow> {
    let definition = serde_json::from_str(&r.get::<_, String>(3)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(WorkflowRow {
        id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        definition,
        revision: r.get(4)?,
        archived: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn check_revision(row: &WorkflowRow, revision: i64) -> Result<()> {
    if row.revision != revision {
        return Err(conflict(
            "REVISION_CHANGED",
            "The workflow changed; reload it before editing",
        ));
    }
    Ok(())
}

impl WorkflowRow {
    pub fn to_json(&self) -> Value {
        json!({"id":self.id,"name":self.name,"description":self.description,
            "definition":self.definition,"revision":self.revision,"archived":self.archived,
            "created_at":rfc3339(self.created_at),"updated_at":rfc3339(self.updated_at)})
    }
}

impl Store {
    pub(crate) fn workflow_in(c: &Connection, id: &str) -> Result<WorkflowRow> {
        Ok(c.query_row(
            &format!("SELECT {WORKFLOW_COLS} FROM workflows WHERE id=?1"),
            [id],
            workflow_row,
        )?)
    }

    pub fn workflow(&self, id: &str) -> Result<WorkflowRow> {
        Self::workflow_in(&self.db(), id)
    }

    pub fn workflows(&self, include_archived: bool) -> Result<Vec<WorkflowRow>> {
        let c = self.db();
        let mut statement = c.prepare(&format!(
            "SELECT {WORKFLOW_COLS} FROM workflows WHERE ?1 OR archived=0 ORDER BY created_at,id"
        ))?;
        let rows = statement
            .query_map([include_archived], workflow_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_workflow(&self, input: &Value, now_ms: i64) -> Result<WorkflowRow> {
        let row = self.tx(|c| Self::create_workflow_in(c, input, now_ms))?;
        self.notify();
        Ok(row)
    }

    pub(crate) fn create_workflow_in(c: &Connection, input: &Value, now_ms: i64) -> Result<WorkflowRow> {
        check_fields(input)?;
        let row = WorkflowRow {
            id: new_uuid(), name: workflow_text(&input["name"], "name")?,
            description: match input.get("description") {
                Some(value) => workflow_text(value, "description")?,
                None => String::new(),
            },
            definition: validate_workflow_def(c, &input["definition"])?,
            revision: 1, archived: false, created_at: now_ms, updated_at: now_ms,
        };
        c.execute("INSERT INTO workflows(id,name,description,definition,revision,archived,created_at,updated_at)
            VALUES(?1,?2,?3,?4,1,0,?5,?5)",
            params![row.id,row.name,row.description,serde_json::to_string(&row.definition)?,now_ms])?;
        Self::audit_in(c, "operator", "workflow.create", &row.id, &row.to_json().to_string())?;
        Ok(row)
    }

    fn save_workflow_in(
        c: &Connection,
        row: &mut WorkflowRow,
        now_ms: i64,
        action: &str,
    ) -> Result<()> {
        row.revision = row
            .revision
            .checked_add(1)
            .ok_or_else(|| internal("Workflow revision overflow"))?;
        row.updated_at = now_ms;
        c.execute("UPDATE workflows SET name=?2,description=?3,definition=?4,revision=?5,archived=?6,updated_at=?7 WHERE id=?1",
            params![row.id,row.name,row.description,serde_json::to_string(&row.definition)?,row.revision,row.archived,row.updated_at])?;
        Self::audit_in(c, "operator", action, &row.id, &row.to_json().to_string())
    }

    pub fn patch_workflow(
        &self,
        id: &str,
        revision: i64,
        patch: &Value,
        now_ms: i64,
    ) -> Result<WorkflowRow> {
        check_fields(patch)?;
        let (row, changed) = self.tx(|c| {
            let current = Self::workflow_in(c, id)?;
            check_revision(&current, revision)?;
            if current.archived {
                return Err(bad("Archived workflows cannot be edited"));
            }
            let mut row = current.clone();
            if let Some(value) = patch.get("name") {
                row.name = workflow_text(value, "name")?;
            }
            if let Some(value) = patch.get("description") {
                row.description = workflow_text(value, "description")?;
            }
            let definition = match patch.get("definition") {
                Some(value) => value.clone(),
                None => serde_json::to_value(&current.definition)?,
            };
            row.definition = validate_workflow_def(c, &definition)?;
            let changed = row.name != current.name
                || row.description != current.description
                || row.definition != current.definition;
            if changed {
                Self::save_workflow_in(c, &mut row, now_ms, "workflow.edit")?;
            }
            Ok((row, changed))
        })?;
        if changed {
            self.notify();
        }
        Ok(row)
    }

    pub fn archive_workflow(&self, id: &str, revision: i64, now_ms: i64) -> Result<WorkflowRow> {
        let (row, changed) = self.tx(|c| {
            let mut row = Self::workflow_in(c, id)?;
            check_revision(&row, revision)?;
            let changed = !row.archived;
            if changed {
                row.archived = true;
                Self::save_workflow_in(c, &mut row, now_ms, "workflow.archive")?;
            }
            Ok((row, changed))
        })?;
        if changed {
            self.notify();
        }
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Db, tempfile::TempDir) {
        let (s, dir) = test_store();
        s.db()
            .execute_batch(
                "INSERT INTO agents(id,name,tool,permissions,created_at,updated_at)
             VALUES('coder','Coder','copilot','guarded',0,0);
             INSERT INTO agents(id,name,tool,permissions,builtin,created_at,updated_at)
             VALUES('krino','Krino','copilot','guarded','assistant',0,0);",
            )
            .unwrap();
        (s, dir)
    }

    fn mission(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"mission","agent":"Coder","title":"Implement",
            "brief":"Do the work","done_when":"Verified","depends_on":deps})
    }

    fn task(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"task","role":"writer","title":"Do it",
            "brief":"Do the work","done_when":"Verified","depends_on":deps})
    }

    fn v2(steps: Value) -> Value {
        json!({"version":2,"steps":steps})
    }

    fn gate(key: &str, deps: &[&str], targets: &[&str]) -> Value {
        json!({"key":key,"kind":"gate","prompt":"Review {{steps.spec.summary}}",
            "send_back_targets":targets,"depends_on":deps})
    }

    // The shared gate helper's prompt references the spec step; these
    // tests do not always have one, so they use a plain prompt.
    fn plain_gate(key: &str, deps: &[&str], targets: &[&str]) -> Value {
        json!({"key":key,"kind":"gate","prompt":"Review",
            "send_back_targets":targets,"depends_on":deps})
    }

    fn feature() -> Value {
        json!({"name":" Feature ","description":" Ship a feature ","definition":{"steps":[
            mission("spec", &[]), gate("gate1", &["spec"], &["spec"]),
            {"key":"build_docs","kind":"parallel","depends_on":["gate1"],"steps":[
                mission("build", &[]), mission("docs", &[])]},
            mission("review", &["build_docs"]),
            gate("gate2", &["review"], &["spec","build","docs","review"]),
            mission("ship", &["gate2"])
        ]}})
    }

    fn assert_bad(s: &Store, def: Value) {
        let err = validate_workflow_def(&s.db(), &def).unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (400, "BAD_REQUEST"),
            "{err}"
        );
    }

    #[test]
    fn m5_pr_driven_blueprint_is_attached_engineering_only_and_configuration_blocked() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        let blueprints = s.workflow_blueprints().unwrap();
        assert_eq!(blueprints.iter().map(|b| b["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["Workspace Health Check", "PR-Driven Delivery"]);
        let delivery = blueprints.iter().find(|b| b["name"] == "PR-Driven Delivery").unwrap();
        let created = s.create_workflow(delivery, 1).unwrap();
        assert_eq!(created.name, "PR-Driven Delivery");
        let steps = delivery["definition"]["steps"].as_array().unwrap();
        let clarify = &steps[0];
        assert_eq!(clarify["model"], "tier:frontier");
        assert_eq!(clarify["role"], "analyst");
        assert_eq!(clarify["extra_addons"], json!([GENERAL]));
        assert_eq!(steps[2]["kind"], "task");
        assert_eq!(steps[2]["isolation"], "worktree");
        assert_eq!(steps[2]["model"], "tier:workhorse");
        assert_eq!(steps[3]["kind"], "gate");
        assert!(steps[3]["prompt"].as_str().unwrap().contains("exact Git commit"));
        assert!(steps[3]["prompt"].as_str().unwrap().contains("approved run workspace"));
        assert!(steps[3]["prompt"].as_str().unwrap().contains("checked commit"));
        assert!(delivery.to_string().find("inputs.pr_url").is_none());
        assert!(steps[4]["command"].as_str().unwrap().contains("Krino-Setup-Required"));
        assert!(delivery["description"].as_str().unwrap().contains("setup-required"));
        let review = &steps[5];
        assert_eq!(review["permissions"], "read-only");
        assert_eq!(review["model"], "tier:frontier");
        assert!(review["brief"].as_str().unwrap().contains("pr_url"));
        assert_eq!(s.addon(ENGINEERING).unwrap().contents["skills"], json!(["tech-design"]));
        assert_eq!(s.addon(ENGINEERING).unwrap().contents["blueprints"][0], *delivery);

        s.attach_addon(ENGINEERING, "coder", false, "operator").unwrap();
        assert_eq!(s.workflow_blueprints().unwrap().len(), 1,
            "detached Engineering must not clutter non-coding blueprint choices");
        assert_eq!(s.workflow_blueprints().unwrap()[0]["name"], "Workspace Health Check");
    }

    #[test]
    fn m5_pr_blueprint_requires_copy_edit_configuration_and_exact_trust_before_run() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let blueprint = pr_driven_delivery_blueprint(GENERAL).unwrap();
        let workflow = s.create_workflow(&blueprint, 1).unwrap();
        let workspace = d.path().to_string_lossy().to_string();
        let trust = json!({
            "revision": workflow.revision,
            "definition": workflow.definition,
            "workspace": workspace,
        });
        let error = s.start_workflow_run_checked(
            &workflow.id, &workspace, &json!({"request":"prototype"}), "unconfigured", 2,
            |_, _| Ok(Some(trust.clone())),
        ).unwrap_err();
        assert_eq!(error.code, "VERIFIER_CONFIGURATION_REQUIRED");
        assert!(s.workflow_runs(Some(&workflow.id), None, 10).unwrap().is_empty());
        assert_eq!(s.db().query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_,i64>(0)).unwrap(), 0,
            "unconfigured start must precede paid mission creation");

        let mut marker_removed = serde_json::to_value(&workflow.definition).unwrap();
        let verifier = marker_removed["steps"].as_array_mut().unwrap().iter_mut()
            .find(|step| step["key"] == "local-test").unwrap();
        verifier["args"] = json!([]);
        let marker_removed = s.patch_workflow(&workflow.id, workflow.revision, &json!({
            "definition": marker_removed,
        }), 3).unwrap();
        let reserved = s.start_workflow_run_checked(
            &marker_removed.id, &workspace, &json!({"request":"prototype"}), "reserved-path", 4,
            |_, row| Ok(Some(json!({
                "revision": row.revision,
                "definition": row.definition,
                "workspace": workspace,
            }))),
        ).unwrap_err();
        assert_eq!(reserved.code, "VERIFIER_CONFIGURATION_REQUIRED",
            "the conspicuous setup path remains unconfigured without a filesystem probe");

        let mut configured = serde_json::to_value(&marker_removed.definition).unwrap();
        let verifier = configured["steps"].as_array_mut().unwrap().iter_mut()
            .find(|step| step["key"] == "local-test").unwrap();
        verifier["command"] = json!(std::env::current_exe().unwrap());
        verifier["args"] = json!(["--configured-fixed-verifier"]);
        let configured = s.patch_workflow(&marker_removed.id, marker_removed.revision, &json!({
            "definition": configured,
        }), 5).unwrap();
        let wrong = s.start_workflow_run_checked(
            &configured.id, &workspace, &json!({"request":"prototype"}), "configured", 6,
            |_, _| Ok(None),
        ).unwrap_err();
        assert_eq!(wrong.code, "SCRIPT_TRUST_REQUIRED");
        let exact = json!({
            "revision": configured.revision,
            "definition": configured.definition,
            "workspace": workspace,
        });
        let run = s.start_workflow_run_checked(
            &configured.id, &workspace, &json!({"request":"prototype"}), "configured", 7,
            |_, _| Ok(Some(exact)),
        ).unwrap();
        assert_eq!(run.status, "running");
    }

    #[test]
    fn m6_pr_blueprint_guards_legacy_and_current_configuration_sentinels() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let workspace = d.path().to_string_lossy().to_string();

        // The sentinel check is about the marker text, not the drive letter,
        // so the verifier paths use the host syntax, as
        // `pr_driven_delivery_blueprint` itself does. On Linux a `C:\...`
        // command is rejected as a non-absolute path before the sentinel
        // check ever runs.
        #[cfg(windows)]
        let (marker_command, configured, setup_path) = (
            r"C:\__KRINO_CONFIGURE_VERIFIER__\verifier.exe",
            r"C:\configured\verifier.exe",
            r"C:\Krino-Setup-Required\verifier.exe",
        );
        #[cfg(not(windows))]
        let (marker_command, configured, setup_path) = (
            "/__KRINO_CONFIGURE_VERIFIER__/verifier.exe",
            "/configured/verifier.exe",
            "/Krino-Setup-Required/verifier.exe",
        );
        for (name, command, args) in [
            ("legacy marker command", marker_command, json!([])),
            ("legacy marker argument", configured, json!(["__KRINO_CONFIGURE_VERIFIER__"])),
            ("legacy setup path", setup_path, json!([])),
            ("current marker command", marker_command, json!([])),
            ("current marker argument", configured, json!(["__KRINO_CONFIGURE_VERIFIER__"])),
            ("current setup path", setup_path, json!([])),
        ] {
            let mut definition = pr_driven_delivery_blueprint(GENERAL).unwrap()["definition"].clone();
            let verifier = definition["steps"].as_array_mut().unwrap().iter_mut()
                .find(|step| step["key"] == "local-test").unwrap();
            verifier["command"] = json!(command);
            verifier["args"] = args;
            let workflow = s.create_workflow(&json!({
                "name": name,
                "definition": definition,
            }), 1).unwrap();
            let error = s.start_workflow_run_checked(
                &workflow.id,
                &workspace,
                &json!({"request": "prototype"}),
                name,
                2,
                |_, row| Ok(Some(json!({
                    "revision": row.revision,
                    "definition": row.definition,
                    "workspace": workspace,
                }))),
            ).unwrap_err();
            assert_eq!(error.code, "VERIFIER_CONFIGURATION_REQUIRED", "{name}: {error}");
        }
    }

    #[test]
    fn m4_workflow_def_rejects_cycles_bad_targets_and_fences_revisions() {
        let (s, _dir) = fixture();
        assert_bad(
            &s,
            json!({"steps":[mission("a", &["b"]),mission("b", &["a"])]}),
        );
        for target in ["gate1", "ship", "missing"] {
            let mut input = feature();
            input["definition"]["steps"][1]["send_back_targets"] = json!([target]);
            assert_bad(&s, input["definition"].clone());
        }
        let row = s.create_workflow(&feature(), 1000).unwrap();
        assert_eq!((row.revision, row.archived), (1, false));
        assert_eq!(
            (row.name.as_str(), row.description.as_str()),
            ("Feature", "Ship a feature")
        );
        let noop = s.patch_workflow(&row.id, 1, &feature(), 2000).unwrap();
        assert_eq!((noop.revision, noop.updated_at), (1, 1000));
        let edited = s
            .patch_workflow(&row.id, 1, &json!({"description":"Changed"}), 3000)
            .unwrap();
        assert_eq!((edited.revision, edited.updated_at), (2, 3000));
        for err in [
            s.patch_workflow(&row.id, 1, &json!({}), 4000).unwrap_err(),
            s.archive_workflow(&row.id, 1, 4000).unwrap_err(),
        ] {
            assert_eq!((err.status, err.code.as_str()), (409, "REVISION_CHANGED"));
        }
        let archived = s.archive_workflow(&row.id, 2, 4000).unwrap();
        assert!(archived.archived);
        assert_eq!(archived.revision, 3);
        assert_eq!(
            s.archive_workflow(&row.id, 3, 5000).unwrap().updated_at,
            4000
        );
        assert!(s
            .patch_workflow(&row.id, 3, &json!({"name":"Edit"}), 5000)
            .is_err());
        assert!(s.workflows(false).unwrap().is_empty());
        assert_eq!(s.workflows(true).unwrap().len(), 1);
        assert_eq!(s.workflow(&row.id).unwrap().definition, row.definition);
    }

    #[test]
    fn gate_routes_must_target_immediate_successors() {
        let (s, _dir) = fixture();
        let bad = json!({"steps":[
            mission("source", &[]),
            {"key":"g","kind":"gate","prompt":"Continue?","depends_on":["source"],
                "send_back_targets":[],"routes":{"publish":["ship"]}},
            mission("review", &["g"]),
            mission("ship", &["review"])
        ]});
        let error = validate_workflow_def(&s.db(), &bad).unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("immediate successors"), "{}", error.message);
    }

    #[test]
    fn m4_workflow_def_placeholders_require_strict_upstream_and_allowed_fields() {
        let (s, _dir) = fixture();
        for placeholder in [
            "{{steps.missing.summary}}",
            "{{steps.spec.raw_secret}}",
            "{{steps.ship.summary}}",
            "{{steps.review.status}}",
            "{{steps.docs.summary}}",
            "{{steps.spec.summary.extra}}",
            "{{steps.spec.summary",
        ] {
            for field in ["title", "brief", "done_when"] {
                let mut input = feature();
                input["definition"]["steps"][2]["steps"][0][field] = json!(placeholder);
                assert_bad(&s, input["definition"].clone());
            }
        }
        let mut input = feature();
        input["definition"]["steps"][3]["brief"] =
            json!("{{inputs.topic}} {{steps.build.summary}} {{steps.docs.mission_code}} {{steps.spec.status}}");
        s.create_workflow(&input, 1000).unwrap();
        input["definition"]["steps"][1]["prompt"] = json!("{{steps.ship.summary}}");
        assert_bad(&s, input["definition"].clone());
        assert_bad(
            &s,
            json!({"steps":[
                mission("spec", &[]), mission("unrelated", &[]),
                gate("review", &["spec"], &["unrelated"])
            ]}),
        );
    }

    #[test]
    fn m4_workflow_def_nested_parallel_normalizes_entry_and_join_edges_idempotently() {
        let (s, _dir) = fixture();
        let input = json!({"name":"Nested","definition":{"steps":[
            mission("spec", &[]),
            {"key":"outer","kind":"parallel","depends_on":["spec"],"steps":[
                {"key":"inner","kind":"parallel","steps":[mission("a", &[]),mission("b", &["a"])]},
                mission("c", &[])
            ]},
            gate("review", &["outer"], &["spec","a","b","c","inner"])
        ]}});
        let row = s.create_workflow(&input, 1).unwrap();
        let normalized = serde_json::to_value(&row.definition).unwrap();
        assert_eq!(
            normalized["steps"][1]["depends_on"],
            json!(["c", "inner", "spec"])
        );
        assert_eq!(
            normalized["steps"][1]["steps"][0]["depends_on"],
            json!(["a", "b", "spec"])
        );
        assert_eq!(
            normalized["steps"][1]["steps"][0]["steps"][0]["depends_on"],
            json!(["spec"])
        );
        assert_eq!(
            normalized["steps"][1]["steps"][0]["steps"][1]["depends_on"],
            json!(["a", "spec"])
        );
        let again = validate_workflow_def(&s.db(), &normalized).unwrap();
        assert_eq!(again, row.definition);
        let mut reordered = normalized.clone();
        reordered["steps"].as_array_mut().unwrap().reverse();
        validate_workflow_def(&s.db(), &reordered).unwrap();
        let mut cyclic = input.clone();
        cyclic["definition"]["steps"][1]["steps"][0]["steps"][0]["depends_on"] = json!(["outer"]);
        assert_bad(&s, cyclic["definition"].clone());
    }

    #[test]
    fn m4_workflow_def_rejects_invalid_structure_and_unknown_or_ineligible_agents() {
        let (s, _dir) = fixture();
        for def in [
            json!({"steps":[]}),
            json!({"steps":[mission("A", &[])]}),
            json!({"steps":[mission(&"a".repeat(49), &[])]}),
            json!({"steps":[mission("a", &["missing"])]}),
            json!({"steps":[mission("a", &["a"])]}),
            json!({"steps":[mission("a", &[]),mission("a", &[])]}),
            json!({"steps":[{"key":"p","kind":"parallel","steps":[]}]}),
            json!({"steps":[mission("spec", &[]), {"key":"p","kind":"parallel","steps":[mission("spec", &[])]}]}),
        ] {
            assert_bad(&s, def);
        }
        for (field, value) in [
            ("agent", json!("missing")),
            ("agent", json!("krino")),
            ("permissions", json!("root")),
            ("isolation", json!("container")),
            ("title", json!(" ")),
            ("brief", json!(false)),
            ("done_when", Value::Null),
            ("unexpected", json!(true)),
        ] {
            let mut step = mission("a", &[]);
            step[field] = value;
            assert_bad(&s, json!({"steps":[step]}));
        }
        s.db()
            .execute("UPDATE agents SET archived=1 WHERE id='coder'", [])
            .unwrap();
        assert_bad(&s, json!({"steps":[mission("a", &[])]}));
    }

    #[test]
    fn m4_workflow_def_resolves_ids_and_preserves_rows_audit_and_snapshots_on_failure() {
        let (s, _dir) = fixture();
        let row = s.create_workflow(&feature(), 1).unwrap();
        let normalized = serde_json::to_value(&row.definition).unwrap();
        assert_eq!(normalized["steps"][0]["agent"], "coder");
        let audit_count = || {
            s.db()
                .query_row("SELECT COUNT(*) FROM audit", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = audit_count();
        assert_eq!(
            s.patch_workflow(&row.id, 1, &json!({"definition":normalized}), 2)
                .unwrap()
                .revision,
            1
        );
        assert_eq!(audit_count(), before);
        let mut invalid = feature();
        invalid["definition"]["steps"][0]["agent"] = json!("unknown");
        assert!(s.create_workflow(&invalid, 2).is_err());
        assert!(s.patch_workflow(&row.id, 1, &invalid, 2).is_err());
        assert_eq!(s.workflow(&row.id).unwrap().definition, row.definition);
        assert_eq!(s.workflows(true).unwrap().len(), 1);
        assert_eq!(audit_count(), before);
        s.db().execute(
            "INSERT INTO workflow_runs(id,workflow_id,definition_revision,definition,workspace_id,status,created_at,updated_at)
             VALUES('snapshot',?1,1,?2,1,'open',1,1)",
            params![row.id, normalized.to_string()],
        ).unwrap();
        s.patch_workflow(
            &row.id,
            1,
            &json!({"definition":{"steps":[mission("replacement", &[])]}}),
            3,
        )
        .unwrap();
        s.archive_workflow(&row.id, 2, 4).unwrap();
        let snapshot: String = s
            .db()
            .query_row(
                "SELECT definition FROM workflow_runs WHERE id='snapshot'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&snapshot).unwrap(),
            normalized
        );
    }

    #[test]
    fn m4_workflow_def_persists_stable_agent_ids_across_rename_and_reopen() {
        let (s, dir) = fixture();
        let mut step = mission("a-1_ok", &[]);
        step["permissions"] = json!("read-only");
        step["isolation"] = json!("worktree");
        let row = s
            .create_workflow(&json!({"name":"Durable","definition":{"steps":[step]}}), 10)
            .unwrap();
        s.db()
            .execute("UPDATE agents SET name='Renamed' WHERE id='coder'", [])
            .unwrap();
        s.patch_workflow(&row.id, 1, &json!({"name":"Updated"}), 20)
            .unwrap();
        drop(s);
        let reopened = Store::open(&dir.path().join("state")).unwrap();
        let saved = reopened.workflow(&row.id).unwrap();
        assert_eq!(saved.name, "Updated");
        assert_eq!(saved.revision, 2);
        assert_eq!(saved.definition, row.definition);
        assert_eq!(saved.created_at, 10);
        assert_eq!(saved.updated_at, 20);
        assert_eq!(reopened.workflows(false).unwrap().len(), 1);
        reopened
            .db()
            .execute("UPDATE agents SET archived=1 WHERE id='coder'", [])
            .unwrap();
        assert!(reopened
            .patch_workflow(&row.id, 2, &json!({"description":"Invalid candidate"}), 30)
            .is_err());
        assert_eq!(reopened.workflow(&row.id).unwrap().revision, 2);
        assert!(reopened.archive_workflow(&row.id, 2, 30).unwrap().archived);
    }

    // Slice 3.4: step schema v2.
    #[test]
    fn v2_task_step_validates_and_stores_its_role() {
        let (s, _dir) = fixture();
        let row = s
            .create_workflow(
                &json!({"name":"Typed","definition":v2(json!([task("spec", &[])]))}),
                1,
            )
            .unwrap();
        assert_eq!(row.definition.version(), 2);
        let stored = serde_json::to_value(&row.definition).unwrap();
        assert_eq!(stored["steps"][0]["kind"], "task");
        assert_eq!(stored["steps"][0]["role"], "writer");
        assert!(stored["steps"][0].get("agent").is_none());
        // A version 2 definition round-trips through validation unchanged.
        assert_eq!(validate_workflow_def(&s.db(), &stored).unwrap(), row.definition);
    }

    #[test]
    fn v1_rejects_task_kind_and_v2_only_fields() {
        let (s, _dir) = fixture();
        // No version field means version 1.
        assert_bad(&s, json!({"steps":[task("a", &[])]}));
        let mut with_schema = task("a", &[]);
        with_schema["input_schema"] = json!({"type":"object"});
        assert_bad(&s, json!({"steps":[with_schema]}));
        let mut with_output = task("a", &[]);
        with_output["output_schema"] = json!({"type":"object"});
        assert_bad(&s, json!({"steps":[with_output]}));
        let mut gate_policy = plain_gate("g", &["a"], &["a"]);
        gate_policy["gate_policy"] = json!({"evaluator":"operator","route_back_to":["a"]});
        assert_bad(&s, json!({"steps":[mission("a", &[]), gate_policy]}));
        assert_bad(&s, json!({"input_schema":{"type":"object"},"steps":[mission("a", &[])]}));
        // The old v1 blueprint shape still validates: stored version 1
        // definitions keep running unmodified.
        let old = json!({"steps":[
            mission("clarify", &[]),
            plain_gate("scope-gate", &["clarify"], &["clarify"]),
            mission("implement", &["scope-gate"]),
        ]});
        validate_workflow_def(&s.db(), &old).unwrap();
    }

    #[test]
    fn v2_rejects_mission_kind_and_bad_versions() {
        let (s, _dir) = fixture();
        assert_bad(&s, v2(json!([mission("a", &[])])));
        assert_bad(&s, json!({"version":0,"steps":[task("a", &[])]}));
        assert_bad(&s, json!({"version":3,"steps":[task("a", &[])]}));
        assert_bad(&s, json!({"version":"2","steps":[task("a", &[])]}));
    }

    #[test]
    fn v2_task_role_gate_policy_and_constraints() {
        let (s, _dir) = fixture();
        for role in ["", " ", "bad\nrole", &"r".repeat(129)] {
            let mut step = task("a", &[]);
            step["role"] = json!(role);
            assert_bad(&s, v2(json!([step])));
        }
        // The other whens are enforced in 3.7: conditional needs a
        // condition, rule/trust need a rule object with a kind.
        for when in ["conditional", "rule", "trust"] {
            let mut step = task("a", &[]);
            step["gate_policy"] = json!({"when":when,"evaluator":"operator"});
            assert_bad(&s, v2(json!([step])));
        }
        // The producing role cannot hold the evaluator role.
        let mut step = task("a", &[]);
        step["role"] = json!("independent_reviewer");
        step["gate_policy"] = json!({"evaluator":"independent_reviewer"});
        assert_bad(&s, v2(json!([step])));
        let mut step = task("a", &[]);
        step["role"] = json!("writer");
        step["gate_policy"] = json!({"evaluator":{"role":"writer"}});
        assert_bad(&s, v2(json!([step])));
        // Runtime and operator evaluators are not roles, so they never
        // collide; a named reviewer role that differs is fine. A runtime
        // evaluator needs a condition to evaluate (slice 3.7).
        for evaluator in [json!("runtime"), json!("operator"), json!({"role":"reviewer"})] {
            let mut step = task("a", &[]);
            let mut policy = json!({"evaluator":evaluator});
            if evaluator == json!("runtime") {
                policy["condition"] = json!({"all":[{"field":"inputs.topic","equals":"x"}]});
            }
            step["gate_policy"] = policy;
            validate_workflow_def(&s.db(), &v2(json!([step]))).unwrap();
        }
        // A gate_policy route_back_to must name strict upstream ancestors.
        let mut step = task("b", &["a"]);
        step["gate_policy"] = json!({"evaluator":"operator","route_back_to":["b"]});
        assert_bad(&s, v2(json!([task("a", &[]), step])));
        let mut step = task("b", &["a"]);
        step["gate_policy"] = json!({"evaluator":"operator","route_back_to":["a"]});
        validate_workflow_def(&s.db(), &v2(json!([task("a", &[]), step]))).unwrap();
        // Constraints: unknown step, non-task target, and a statically
        // identical binding are all rejected.
        let mut step = task("b", &["a"]);
        step["constraints"] = json!({"not_same_agent_as":"missing"});
        assert_bad(&s, v2(json!([task("a", &[]), step])));
        let mut step = task("b", &["a"]);
        step["constraints"] = json!({"not_same_agent_as":"g"});
        assert_bad(&s, v2(json!([task("a", &[]), plain_gate("g", &["a"], &[]), step])));
        let mut step = task("b", &["a"]);
        step["constraints"] = json!({"not_same_agent_as":"a"});
        assert_bad(&s, v2(json!([task("a", &[]), step])));
        let mut step = task("b", &["a"]);
        step["role"] = json!("coder");
        step["constraints"] = json!({"not_same_agent_as":"a"});
        validate_workflow_def(&s.db(), &v2(json!([task("a", &[]), step]))).unwrap();
        // Constraints live on task steps: a mission step cannot carry
        // one (unknown field), and the static same-binding check runs
        // on task pairs above.
        let mut second = mission("b", &["a"]);
        second["constraints"] = json!({"not_same_agent_as":"a"});
        assert_bad(&s, json!({"steps":[mission("a", &[]), second]}));
    }

    #[test]
    fn v2_gate_policy_alias_must_agree_with_send_back_targets() {
        let (s, _dir) = fixture();
        let mut gate = plain_gate("g", &["a"], &["a"]);
        gate["gate_policy"] = json!({"evaluator":"operator","route_back_to":["a"]});
        validate_workflow_def(&s.db(), &v2(json!([task("a", &[]), gate]))).unwrap();
        let mut gate = plain_gate("g", &["a"], &["a"]);
        gate["gate_policy"] = json!({"evaluator":"operator","route_back_to":[]});
        assert_bad(&s, v2(json!([task("a", &[]), gate])));
        // Policy alone supplies the targets; the alias may be omitted.
        // (A runtime evaluator needs a condition, slice 3.7.)
        let policy_only = json!({"key":"g","kind":"gate","prompt":"Review",
            "depends_on":["a"],"gate_policy":{"evaluator":"runtime","route_back_to":["a"],
                "condition":{"all":[{"field":"inputs.topic","equals":"x"}]}}});
        validate_workflow_def(&s.db(), &v2(json!([task("a", &[]), policy_only]))).unwrap();
        // Targets must still be strict upstream ancestors either way.
        let mut gate = plain_gate("g", &["a"], &["missing"]);
        gate["gate_policy"] = json!({"evaluator":"operator","route_back_to":["missing"]});
        assert_bad(&s, v2(json!([task("a", &[]), gate])));
        // artifact_input is a label until the artifact registry (3.9).
        let mut gate = plain_gate("g", &["a"], &[]);
        gate["artifact_input"] = json!(" ");
        assert_bad(&s, v2(json!([task("a", &[]), gate])));
        let mut gate = plain_gate("g", &["a"], &[]);
        gate["artifact_input"] = json!("spec-report v3");
        validate_workflow_def(&s.db(), &v2(json!([task("a", &[]), gate]))).unwrap();
    }

    #[test]
    fn failure_policy_retry_limit_and_compensation_validation() {
        let (s, _dir) = fixture();
        for policy in ["fail_run", "pause_for_operator", "compensate_and_stop"] {
            for step in [task("a", &[]), mission("a", &[])] {
                let mut step = step;
                step["failure_policy"] = json!(policy);
                let def = if step["kind"] == "mission" {
                    json!({"steps":[step]})
                } else {
                    v2(json!([step]))
                };
                validate_workflow_def(&s.db(), &def).unwrap();
            }
            let mut script = json!({"key":"a","kind":"script","command":"/bin/true"});
            script["failure_policy"] = json!(policy);
            validate_workflow_def(&s.db(), &v2(json!([script]))).unwrap();
            let mut gate = plain_gate("a", &[], &[]);
            gate["failure_policy"] = json!(policy);
            validate_workflow_def(&s.db(), &v2(json!([gate]))).unwrap();
        }
        let mut step = task("a", &[]);
        step["failure_policy"] = json!("retry_forever");
        assert_bad(&s, v2(json!([step])));
        for limit in [0, 1, 10] {
            let mut step = task("a", &[]);
            step["retry_limit"] = json!(limit);
            validate_workflow_def(&s.db(), &v2(json!([step]))).unwrap();
        }
        let mut step = task("a", &[]);
        step["retry_limit"] = json!(11);
        assert_bad(&s, v2(json!([step])));
        for kind in ["gate", "parallel"] {
            let mut step = if kind == "gate" {
                plain_gate("a", &[], &[])
            } else {
                json!({"key":"a","kind":"parallel","steps":[task("b", &[])]})
            };
            step["retry_limit"] = json!(1);
            assert_bad(&s, v2(json!([step])));
        }
        let mut step = task("a", &[]);
        step["compensation"] = json!({"action":" "});
        assert_bad(&s, v2(json!([step])));
        let mut step = task("a", &[]);
        step["compensation"] = json!({"action":"roll back the deploy"});
        validate_workflow_def(&s.db(), &v2(json!([step]))).unwrap();
        let mut step = task("a", &[]);
        step["name"] = json!(" ");
        assert_bad(&s, v2(json!([step])));
        let mut step = task("a", &[]);
        step["name"] = json!("Clarify scope");
        validate_workflow_def(&s.db(), &v2(json!([step]))).unwrap();
    }

    #[test]
    fn json_schema_subset_validation() {
        // Structural validation.
        for schema in [
            json!(true),
            json!(false),
            json!({"type":"object","properties":{"topic":{"type":"string"}},"required":["topic"],"additionalProperties":false}),
            json!({"type":["string","null"],"minLength":1,"maxLength":10}),
            json!({"allOf":[{"type":"object"},{"required":["a"]}]}),
            json!({"anyOf":[{"type":"string"},{"type":"integer"}]}),
            json!({"not":{"type":"null"}}),
            json!({"enum":["a","b"],"const":"a"}),
            json!({"items":{"type":"integer"},"minItems":1,"maxItems":3}),
            json!({"prefixItems":[{"type":"string"}],"items":{"type":"number"}}),
        ] {
            validate_json_schema(&schema).unwrap();
        }
        for schema in [
            json!("object"),
            json!(42),
            json!({"type":"str"}),
            json!({"type":42}),
            json!({"properties":{"a":42}}),
            json!({"required":"a"}),
            json!({"required":[1]}),
            json!({"enum":[]}),
            json!({"minimum":"1"}),
            json!({"minLength":-1}),
            json!({"minLength":1.5}),
            json!({"$ref":"#/definitions/x"}),
            json!({"pattern":"^a+$"}),
            json!({"unknownKeyword":true}),
            json!({"allOf":[]}),
            json!({"items":42}),
        ] {
            validate_json_schema(&schema).unwrap_err();
        }
        // Instance validation.
        let schema = json!({"type":"object","properties":{
            "topic":{"type":"string","minLength":1},
            "count":{"type":"integer","minimum":1,"maximum":5},
            "tags":{"type":"array","items":{"type":"string"},"maxItems":2}},
            "required":["topic"],"additionalProperties":false});
        validate_against_schema(&json!({"topic":"x","count":2,"tags":["a"]}), &schema).unwrap();
        for value in [
            json!({"count":2}),
            json!({"topic":""}),
            json!({"topic":"x","count":0}),
            json!({"topic":"x","count":6}),
            json!({"topic":"x","count":1.5}),
            json!({"topic":"x","extra":1}),
            json!({"topic":"x","tags":["a","b","c"]}),
            json!({"topic":"x","tags":[1]}),
            json!("not an object"),
        ] {
            validate_against_schema(&value, &schema).unwrap_err();
        }
        validate_against_schema(&json!("a"), &json!({"enum":["a","b"]})).unwrap();
        validate_against_schema(&json!("c"), &json!({"enum":["a","b"]})).unwrap_err();
        validate_against_schema(&json!(3), &json!({"oneOf":[{"type":"integer"},{"minimum":2}]})).unwrap_err();
        validate_against_schema(&json!(1), &json!({"oneOf":[{"type":"integer"},{"minimum":2}]})).unwrap();
        validate_against_schema(&json!(null), &json!(false)).unwrap_err();
        validate_against_schema(&json!(null), &json!(true)).unwrap();
    }

    // Slice 3.6: loop, split, join and wait steps.
    fn loop_step(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"loop","depends_on":deps,
            "body_steps":[task("reviewer", &[])],
            "until":{"all":[{"step":"reviewer","path":"verdict","equals":"approved"}]},
            "max_iterations":3})
    }

    fn split_step(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"split","depends_on":deps,
            "fan_out_source":"{{inputs.items}}",
            "branch":{"role":"writer"},
            "on_empty":"skip_join"})
    }

    fn join_step(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"join","depends_on":deps,
            "strategy":"verify","result_schema":{"type":"array"},"on_branch_failure":"fail"})
    }

    fn wait_step(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"wait","depends_on":deps,"event_key":"reply_received",
            "correlation_key":"{{inputs.ticket}}","timeout_seconds":60,
            "on_timeout":"escalate"})
    }

    #[test]
    fn v2_loop_split_join_wait_validate_and_v1_rejects_them() {
        let (s, _dir) = fixture();
        let defs = [
            v2(json!([loop_step("loop", &[])])),
            v2(json!([split_step("split", &[]), join_step("join", &["split"])])),
            v2(json!([wait_step("wait", &[])])),
        ];
        for def in defs {
            validate_workflow_def(&s.db(), &def).unwrap();
        }
        for step in [
            loop_step("loop", &[]),
            split_step("split", &[]),
            join_step("join", &["split"]),
            wait_step("wait", &[]),
        ] {
            assert_bad(&s, json!({"steps":[step]}));
        }
        // A version 2 definition round-trips unchanged.
        let def = v2(json!([
            task("fetch", &[]),
            split_step("fan", &["fetch"]),
            join_step("collect", &["fan"]),
            task("ship", &["collect"]),
        ]));
        let row = s
            .create_workflow(&json!({"name":"Split","definition":def}), 1)
            .unwrap();
        assert_eq!(row.definition.version(), 2);
        assert_eq!(
            validate_workflow_def(&s.db(), &serde_json::to_value(&row.definition).unwrap()).unwrap(),
            row.definition
        );
    }

    #[test]
    fn loop_until_and_body_rules() {
        let (s, _dir) = fixture();
        // Until needs at least one condition, naming a body step, with
        // exactly one operator and a well-formed path.
        for until in [
            json!({"all":[]}),
            json!({"all":[{"step":"missing","equals":"approved"}]}),
            json!({"all":[{"step":"reviewer","equals":"a","not_equals":"b"}]}),
            json!({"all":[{"step":"reviewer"}]}),
            json!({"all":[{"step":"reviewer","path":"a..b","equals":"x"}]}),
            json!({"all":[{"step":"reviewer","path":"","equals":"x"}]}),
        ] {
            let mut step = loop_step("loop", &[]);
            step["until"] = until;
            assert_bad(&s, v2(json!([step])));
        }
        for until in [
            json!({"all":[{"step":"reviewer","equals":"approved"}]}),
            json!({"any":[{"step":"reviewer","contains":"ok"}]}),
            json!({"all":[{"step":"reviewer","path":"verdict","not_equals":"changes"}],
                   "any":[{"step":"reviewer","equals":"approved"}]}),
        ] {
            let mut step = loop_step("loop", &[]);
            step["until"] = until;
            validate_workflow_def(&s.db(), &v2(json!([step]))).unwrap();
        }
        // The body must be nonempty, hold executing steps and gates
        // only, and depend only within itself.
        let mut step = loop_step("loop", &[]);
        step["body_steps"] = json!([]);
        assert_bad(&s, v2(json!([step])));
        let mut step = loop_step("loop", &[]);
        step["body_steps"] = json!([loop_step("inner", &[])]);
        assert_bad(&s, v2(json!([step])));
        let mut step = loop_step("loop", &[]);
        step["body_steps"] = json!([split_step("inner", &[])]);
        assert_bad(&s, v2(json!([step])));
        let mut step = loop_step("loop", &[]);
        step["body_steps"] = json!([{"key":"p","kind":"parallel","steps":[task("a", &[])]}]);
        assert_bad(&s, v2(json!([step])));
        let mut step = loop_step("loop", &["fetch"]);
        step["body_steps"] = json!([task("reviewer", &["fetch"])]);
        assert_bad(&s, v2(json!([task("fetch", &[]), step])));
        // max_iterations is bounded; feedback_input is a label.
        for max in [0, 1001] {
            let mut step = loop_step("loop", &[]);
            step["max_iterations"] = json!(max);
            assert_bad(&s, v2(json!([step])));
        }
        let mut step = loop_step("loop", &[]);
        step["feedback_input"] = json!(" ");
        assert_bad(&s, v2(json!([step])));
        let mut step = loop_step("loop", &[]);
        step["feedback_input"] = json!("previous");
        validate_workflow_def(&s.db(), &v2(json!([step]))).unwrap();
        // A body step may name upstream steps in its brief — the loop's
        // prerequisites flow to the body — but not steps after the loop.
        let mut step = loop_step("loop", &["fetch"]);
        step["body_steps"] = json!([{
            "key":"reviewer","kind":"task","role":"writer","title":"Review",
            "brief":"Check {{steps.fetch.summary}}","done_when":"Done"}]);
        validate_workflow_def(&s.db(), &v2(json!([task("fetch", &[]), step]))).unwrap();
        let mut step = loop_step("loop", &[]);
        step["body_steps"] = json!([{
            "key":"reviewer","kind":"task","role":"writer","title":"Review",
            "brief":"Check {{steps.ship.summary}}","done_when":"Done"}]);
        assert_bad(&s, v2(json!([step, task("ship", &["loop"])])));
    }

    #[test]
    fn split_definition_rules() {
        let (s, _dir) = fixture();
        let pair = |split: Value| {
            v2(json!([split, join_step("collect", &["fan"])]))
        };
        // Exactly one fan-out source.
        let mut split = split_step("fan", &[]);
        split["cardinality"] = json!(3);
        assert_bad(&s, pair(split));
        let mut split = split_step("fan", &[]);
        split.as_object_mut().unwrap().remove("fan_out_source");
        assert_bad(&s, pair(split));
        // Cardinality is bounded.
        for count in [0, 101] {
            let mut split = split_step("fan", &[]);
            split.as_object_mut().unwrap().remove("fan_out_source");
            split["cardinality"] = json!(count);
            assert_bad(&s, pair(split));
        }
        // Exactly one branch definition form.
        let mut split = split_step("fan", &[]);
        split["branches"] = json!([{"role":"writer"}]);
        assert_bad(&s, pair(split));
        let mut split = split_step("fan", &[]);
        split.as_object_mut().unwrap().remove("branch");
        assert_bad(&s, pair(split));
        let mut split = split_step("fan", &[]);
        split.as_object_mut().unwrap().remove("branch");
        split["branches"] = json!([{"role":"writer"}, {"role":"coder"}]);
        validate_workflow_def(&s.db(), &pair(split)).unwrap();
        // Branch roles, schemas and overrides are checked.
        for (field, value) in [
            ("role", json!(" ")),
            ("role", json!("bad\nrole")),
            ("title", json!(" ")),
            ("brief", json!(" ")),
            ("done_when", json!(" ")),
            ("input_schema", json!({"$ref":"#/x"})),
            ("output_schema", json!({"pattern":"^a$"})),
            ("retry_limit", json!(11)),
        ] {
            let mut split = split_step("fan", &[]);
            split["branch"][field] = value;
            assert_bad(&s, pair(split));
        }
        let mut split = split_step("fan", &[]);
        split["branch"]["retry_limit"] = json!(2);
        split["branch"]["failure_policy"] = json!("pause_for_operator");
        split["branch"]["input_schema"] = json!({"type":"string"});
        validate_workflow_def(&s.db(), &pair(split)).unwrap();
        // Isolation is worktree when declared.
        let mut split = split_step("fan", &[]);
        split["isolation"] = json!("container");
        assert_bad(&s, pair(split));
        let mut split = split_step("fan", &[]);
        split["isolation"] = json!("worktree");
        validate_workflow_def(&s.db(), &pair(split)).unwrap();
    }

    #[test]
    fn split_join_pairing_is_exact() {
        let (s, _dir) = fixture();
        // A join must depend on exactly one split.
        assert_bad(&s, v2(json!([join_step("collect", &[])])));
        assert_bad(
            &s,
            v2(json!([
                split_step("a", &[]),
                split_step("b", &[]),
                join_step("collect", &["a", "b"]),
            ])),
        );
        // A split needs exactly one join.
        assert_bad(&s, v2(json!([split_step("fan", &[])])));
        assert_bad(
            &s,
            v2(json!([
                split_step("fan", &[]),
                join_step("one", &["fan"]),
                join_step("two", &["fan"]),
            ])),
        );
        // The pairing is satisfied by one join on the one split.
        validate_workflow_def(
            &s.db(),
            &v2(json!([split_step("fan", &[]), join_step("collect", &["fan"])])),
        )
        .unwrap();
    }

    #[test]
    fn wait_timeout_routing_rules() {
        let (s, _dir) = fixture();
        // event_key and timeout bounds.
        for (field, value) in [
            ("event_key", json!(" ")),
            ("event_key", json!("bad\nkey")),
            ("timeout_seconds", json!(0)),
            ("timeout_seconds", json!(2_592_001)),
            ("correlation_key", json!(" ")),
        ] {
            let mut step = wait_step("hold", &[]);
            step[field] = value;
            assert_bad(&s, v2(json!([step])));
        }
        // A timeout may route back to an upstream ancestor.
        let back = json!({"key":"hold","kind":"wait","depends_on":["fetch"],
            "event_key":"reply_received","timeout_seconds":60,
            "on_timeout":{"route":"fetch"},"route_back_to":["fetch"]});
        validate_workflow_def(&s.db(), &v2(json!([task("fetch", &[]), back]))).unwrap();
        // ... or forward to a declared immediate successor.
        let forward = json!({"key":"hold","kind":"wait","depends_on":["fetch"],
            "event_key":"reply_received","timeout_seconds":60,
            "on_timeout":{"route":"escalate"}});
        validate_workflow_def(
            &s.db(),
            &v2(json!([
                task("fetch", &[]),
                forward,
                task("escalate", &["hold"]),
            ])),
        )
        .unwrap();
        // ... but not to an unrelated step, an unknown step, or a step
        // that is neither an ancestor nor a successor.
        let unrelated = json!({"key":"hold","kind":"wait","depends_on":["fetch"],
            "event_key":"reply_received","timeout_seconds":60,
            "on_timeout":{"route":"other"}});
        assert_bad(
            &s,
            v2(json!([task("fetch", &[]), unrelated, task("other", &[])])),
        );
        let unknown = json!({"key":"hold","kind":"wait","depends_on":["fetch"],
            "event_key":"reply_received","timeout_seconds":60,
            "on_timeout":{"route":"missing"}});
        assert_bad(&s, v2(json!([task("fetch", &[]), unknown])));
        let mut step = wait_step("hold", &["fetch"]);
        step["route_back_to"] = json!(["missing"]);
        assert_bad(&s, v2(json!([task("fetch", &[]), step])));
        let mut step = wait_step("hold", &["fetch"]);
        step["route_back_to"] = json!(["other"]);
        assert_bad(
            &s,
            v2(json!([task("fetch", &[]), step, task("other", &[])])),
        );
        // A correlation key may name upstream steps only.
        let mut step = wait_step("hold", &["fetch"]);
        step["correlation_key"] = json!("{{steps.ship.summary}}");
        assert_bad(
            &s,
            v2(json!([task("fetch", &[]), step, task("ship", &["hold"])])),
        );
    }

    #[test]
    fn control_steps_reject_retry_limit_and_parallel_nesting() {
        let (s, _dir) = fixture();
        for mut step in [
            loop_step("loop", &[]),
            split_step("fan", &[]),
            join_step("collect", &["fan"]),
            wait_step("hold", &[]),
        ] {
            step["retry_limit"] = json!(1);
            let def = if step["kind"] == "join" {
                v2(json!([split_step("fan", &[]), step]))
            } else {
                v2(json!([step]))
            };
            assert_bad(&s, def);
        }
        // Control steps may not nest inside a parallel group.
        for child in [
            loop_step("loop", &[]),
            split_step("fan", &[]),
            join_step("collect", &["fan"]),
            wait_step("hold", &[]),
        ] {
            let group = json!({"key":"g","kind":"parallel","steps":[child]});
            let def = if group["steps"][0]["kind"] == "join" {
                v2(json!([split_step("fan", &[]), group]))
            } else {
                v2(json!([group]))
            };
            assert_bad(&s, def);
        }
    }

    #[test]
    fn migrated_pr_blueprint_is_v2_and_old_blueprint_still_validates() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let blueprint = pr_driven_delivery_blueprint(GENERAL).unwrap();
        assert_eq!(blueprint["definition"]["version"], 2);
        let created = s.create_workflow(&blueprint, 1).unwrap();
        assert_eq!(created.definition.version(), 2);
        let steps = blueprint["definition"]["steps"].as_array().unwrap();
        assert_eq!(steps[0]["kind"], "task");
        assert_eq!(steps[0]["role"], "analyst");
        assert_eq!(steps[1]["gate_policy"]["route_back_to"], json!(["clarify"]));
        assert!(steps[1].get("send_back_targets").is_none());
        assert_eq!(steps[6]["gate_policy"]["route_back_to"], json!(["implement", "local-test"]));
    }

    // Slice 3.7: GatePolicy `when` and conditions.
    #[test]
    fn conditional_gate_requires_a_condition() {
        let (s, _d) = fixture();
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"conditional","route_back_to":["spec"]}}]));
        assert_bad(&s, def);
    }

    #[test]
    fn conditional_gate_with_a_valid_condition_validates() {
        let (s, _d) = fixture();
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"conditional","route_back_to":["spec"],
                "condition":{"all":[{"field":"inputs.topic","equals":"x"}]}}}]));
        validate_workflow_def(&s.db(), &def).unwrap();
    }

    #[test]
    fn rule_and_trust_gates_require_a_rule_with_a_kind() {
        let (s, _d) = fixture();
        for when in ["rule", "trust"] {
            let def = v2(json!([task("spec", &[]),
                {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
                 "gate_policy":{"evaluator":"operator","when":when,"route_back_to":["spec"]}}]));
            assert_bad(&s, def);
        }
        // A rule gate keeps the relax_after_approvals rule (now
        // evaluated at the gate); a trust gate needs the auto-send
        // declaration instead.
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"rule","route_back_to":["spec"],
                "rule":{"kind":"relax_after_approvals","n":3}}}]));
        validate_workflow_def(&s.db(), &def).unwrap();
        // A rule gate accepts only relax_after_approvals with an
        // integer n >= 1.
        for rule in [
            json!({"kind":"other","n":3}),
            json!({"kind":"relax_after_approvals","n":0}),
            json!({"kind":"relax_after_approvals"}),
            json!({"kind":"relax_after_approvals","n":"3"}),
        ] {
            let def = v2(json!([task("spec", &[]),
                {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
                 "gate_policy":{"evaluator":"operator","when":"rule","route_back_to":["spec"],
                    "rule":rule}}]));
            assert_bad(&s, def);
        }
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"trust","route_back_to":["spec"],
                "rule":{"kind":"relax_after_approvals","n":3}}}]));
        assert_bad(&s, def);
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"trust","route_back_to":["spec"],
                "rule":{"kind":"auto_send"}}}]));
        assert_bad(&s, def);
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"trust","route_back_to":["spec"],
                "rule":{"kind":"auto_send","action_kinds":["external_publish","nope"]}}}]));
        assert_bad(&s, def);
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"trust","route_back_to":["spec"],
                "rule":{"kind":"auto_send","action_kinds":["external_publish"]}}}]));
        validate_workflow_def(&s.db(), &def).unwrap();
    }

    #[test]
    fn runtime_evaluator_requires_a_condition() {
        let (s, _d) = fixture();
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"runtime","route_back_to":["spec"]}}]));
        assert_bad(&s, def);
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"runtime","route_back_to":["spec"],
                "condition":{"all":[{"field":"inputs.topic","equals":"x"}]}}}]));
        validate_workflow_def(&s.db(), &def).unwrap();
    }

    #[test]
    fn gate_condition_referencing_an_unknown_step_is_rejected() {
        let (s, _d) = fixture();
        let def = v2(json!([task("spec", &[]),
            {"key":"g","kind":"gate","prompt":"Review","depends_on":["spec"],
             "gate_policy":{"evaluator":"operator","when":"conditional","route_back_to":["spec"],
                "condition":{"all":[{"field":"steps.nope.result","equals":"ok"}]}}}]));
        assert_bad(&s, def);
    }

    #[test]
    fn human_task_is_v2_only_and_validates_its_fields() {
        let (s, _d) = fixture();
        let human = json!({"key":"h","kind":"human_task","title":"Merge","brief":"Merge the PR","done_when":"Merged","depends_on":[]});
        // v1 rejects it.
        assert_bad(&s, json!({"steps":[human.clone()]}));
        // v2 accepts it, with and without a due date.
        validate_workflow_def(&s.db(), &v2(json!([human.clone()]))).unwrap();
        let mut due = human.clone();
        due["due_after_seconds"] = json!(3600);
        due["on_overdue"] = json!("escalate");
        validate_workflow_def(&s.db(), &v2(json!([due]))).unwrap();
        // A due date over one year is rejected.
        let mut late = human.clone();
        late["due_after_seconds"] = json!(31_536_001);
        assert_bad(&s, v2(json!([late])));
        // An empty title is rejected.
        let mut blank = human;
        blank["title"] = json!("");
        assert_bad(&s, v2(json!([blank])));
    }
}
