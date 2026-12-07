//! Traces: a path of the model as a list of `{actor, action, args}` steps with
//! the expected bucket state after each (M17 replays them against the real
//! `lunix-sync` on the fault store).

use stateright::{Model, Path};

use crate::json::{Json, JsonError};
use crate::model::{Action, LunixModel};
use crate::state::{Commit, Kind, State};

/// What can go wrong reading or replaying a trace.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TraceError {
    /// The text is not JSON.
    #[error("trace json: {0}")]
    Json(#[from] JsonError),
    /// The JSON does not have the trace shape.
    #[error("trace shape: {0}")]
    Shape(&'static str),
    /// Step `step` names an action the model does not know.
    #[error("step {step}: unknown action")]
    UnknownAction {
        /// Step index.
        step: usize,
    },
    /// Step `step` is not enabled in the state the previous steps reach.
    #[error("step {step}: action not enabled")]
    NotEnabled {
        /// Step index.
        step: usize,
    },
    /// After step `step` the model's bucket differs from the trace's.
    #[error("step {step}: bucket differs from the model's")]
    BucketDiffers {
        /// Step index.
        step: usize,
    },
}

/// The lease as the bucket holds it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LeaseView {
    /// Epoch.
    pub epoch: u8,
    /// Owner index.
    pub owner: u8,
    /// Deadline on the writer's wall clock.
    pub deadline: i8,
    /// Released.
    pub released: bool,
    /// ETag counter.
    pub etag: u8,
}

/// A commit object on the bucket.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CommitView {
    /// Slot (`commit_seq` minus one).
    pub slot: u8,
    /// `FULL` or `EPOCH`.
    pub kind: String,
    /// Epoch.
    pub epoch: u8,
    /// Owner index.
    pub owner: u8,
    /// Object ids named.
    pub names: Vec<u8>,
    /// Write-sequence cut.
    pub cut: u8,
}

/// The bucket's observable state.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BucketView {
    /// The lease object.
    pub lease: Option<LeaseView>,
    /// The commit objects present (deleted ones omitted).
    pub commits: Vec<CommitView>,
    /// The object ids present.
    pub objects: Vec<u8>,
}

/// One step: who did what, and the bucket after it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Step {
    /// `env` or `o<k>`.
    pub actor: String,
    /// The action's name.
    pub action: String,
    /// The action's arguments (the actor excluded).
    pub args: Vec<i64>,
    /// The bucket after the step.
    pub bucket: BucketView,
}

/// A trace of one configuration.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Trace {
    /// `normal` or `steal`, plus the mutant if any.
    pub config: String,
    /// The steps from the initial state.
    pub steps: Vec<Step>,
}

fn ids(mask: u16) -> Vec<u8> {
    (0u8..16)
        .filter(|i| mask & (1u16 << u32::from(*i)) != 0)
        .collect()
}

/// The observable bucket of a state.
pub fn bucket_view(s: &State) -> BucketView {
    let commits = (0u8..)
        .zip(s.bucket.commits.iter())
        .filter_map(|(slot, c)| {
            let c: &Commit = c.as_ref()?;
            if s.bucket.cdel & (1u8 << slot) != 0 {
                return None;
            }
            Some(CommitView {
                slot,
                kind: match c.kind {
                    Kind::Full => "FULL".to_owned(),
                    Kind::Epoch => "EPOCH".to_owned(),
                },
                epoch: c.epoch,
                owner: c.owner,
                names: ids(c.names),
                cut: c.cut,
            })
        })
        .collect();
    BucketView {
        lease: s.bucket.lease.map(|l| LeaseView {
            epoch: l.epoch,
            owner: l.owner,
            deadline: l.deadline,
            released: l.released,
            etag: l.etag,
        }),
        commits,
        objects: ids(s.bucket.objs),
    }
}

fn b2i(b: bool) -> i64 {
    i64::from(b)
}

/// An action as `(actor, name, args)`.
pub fn action_parts(a: &Action) -> (Option<u8>, &'static str, Vec<i64>) {
    let n = |v: u8| i64::from(v);
    match *a {
        Action::Tick => (None, "Tick", vec![]),
        Action::Pause(o) => (Some(o), "Pause", vec![]),
        Action::Resume(o) => (Some(o), "Resume", vec![]),
        Action::Crash(o) => (Some(o), "Crash", vec![]),
        Action::Restart(o) => (Some(o), "Restart", vec![]),
        Action::Acquire(o, steal, off) => (Some(o), "Acquire", vec![b2i(steal), i64::from(off)]),
        Action::Renew(o, off) => (Some(o), "Renew", vec![i64::from(off)]),
        Action::Release(o) => (Some(o), "Release", vec![]),
        Action::SelfFence(o) => (Some(o), "SelfFence", vec![]),
        Action::Reconcile(o) => (Some(o), "Reconcile", vec![]),
        Action::EpochPut(o) => (Some(o), "EpochPut", vec![]),
        Action::EpochInstall(o) => (Some(o), "EpochInstall", vec![]),
        Action::Write(o) => (Some(o), "Write", vec![]),
        Action::Full(o, drop, add) => (Some(o), "Full", vec![i64::from(drop), b2i(add)]),
        Action::Reference(o, id) => (Some(o), "Reference", vec![n(id)]),
        Action::Upload(o, id) => (Some(o), "Upload", vec![n(id)]),
        Action::Publish(o) => (Some(o), "Publish", vec![]),
        Action::PublishAhead(o) => (Some(o), "PublishAhead", vec![]),
        Action::LandPub(o, seen) => (Some(o), "LandPub", vec![b2i(seen)]),
        Action::LandGc(o, seen) => (Some(o), "LandGc", vec![b2i(seen)]),
        Action::Mark(o) => (Some(o), "Mark", vec![]),
        Action::Delete(o, id) => (Some(o), "Delete", vec![n(id)]),
        Action::Orphan(o, id) => (Some(o), "Orphan", vec![n(id)]),
        Action::DelCommit(o) => (Some(o), "DelCommit", vec![]),
        Action::Evict(o, id) => (Some(o), "Evict", vec![n(id)]),
        Action::LandOldPub(o) => (Some(o), "LandOldPub", vec![]),
        Action::LandOldGc(o) => (Some(o), "LandOldGc", vec![]),
        Action::LandCDel(o) => (Some(o), "LandCDel", vec![]),
        Action::EpochPutLost(o) => (Some(o), "EpochPutLost", vec![]),
        Action::AcquireLost(o, steal, off) => {
            (Some(o), "AcquireLost", vec![b2i(steal), i64::from(off)])
        }
        Action::RenewLost(o, off) => (Some(o), "RenewLost", vec![i64::from(off)]),
        Action::Detach(o) => (Some(o), "Detach", vec![]),
        Action::ReconcileStale(o, v) => (Some(o), "ReconcileStale", vec![n(v)]),
        Action::LeaseDelete => (None, "LeaseDelete", vec![]),
        Action::AcquireReadBack(o) => (Some(o), "AcquireReadBack", vec![]),
    }
}

/// The inverse of [`action_parts`].
pub fn action_from_parts(actor: Option<u8>, name: &str, args: &[i64]) -> Option<Action> {
    let u = |i: usize| args.get(i).and_then(|v| u8::try_from(*v).ok());
    let flag = |i: usize| args.get(i).map(|v| *v != 0);
    match name {
        "Tick" => return Some(Action::Tick),
        "LeaseDelete" => return Some(Action::LeaseDelete),
        _ => {}
    }
    let o = actor?;
    Some(match name {
        "Pause" => Action::Pause(o),
        "Resume" => Action::Resume(o),
        "Crash" => Action::Crash(o),
        "Restart" => Action::Restart(o),
        "Acquire" => Action::Acquire(o, flag(0)?, i8::try_from(*args.get(1)?).ok()?),
        "Renew" => Action::Renew(o, i8::try_from(*args.first()?).ok()?),
        "Release" => Action::Release(o),
        "SelfFence" => Action::SelfFence(o),
        "Reconcile" => Action::Reconcile(o),
        "EpochPut" => Action::EpochPut(o),
        "EpochInstall" => Action::EpochInstall(o),
        "Write" => Action::Write(o),
        "Full" => Action::Full(o, u16::try_from(*args.first()?).ok()?, flag(1)?),
        "Reference" => Action::Reference(o, u(0)?),
        "Upload" => Action::Upload(o, u(0)?),
        "Publish" => Action::Publish(o),
        "PublishAhead" => Action::PublishAhead(o),
        "LandPub" => Action::LandPub(o, flag(0)?),
        "LandGc" => Action::LandGc(o, flag(0)?),
        "Mark" => Action::Mark(o),
        "Delete" => Action::Delete(o, u(0)?),
        "Orphan" => Action::Orphan(o, u(0)?),
        "DelCommit" => Action::DelCommit(o),
        "Evict" => Action::Evict(o, u(0)?),
        "LandOldPub" => Action::LandOldPub(o),
        "LandOldGc" => Action::LandOldGc(o),
        "LandCDel" => Action::LandCDel(o),
        "EpochPutLost" => Action::EpochPutLost(o),
        "AcquireLost" => Action::AcquireLost(o, flag(0)?, i8::try_from(*args.get(1)?).ok()?),
        "RenewLost" => Action::RenewLost(o, i8::try_from(*args.first()?).ok()?),
        "Detach" => Action::Detach(o),
        "AcquireReadBack" => Action::AcquireReadBack(o),
        "ReconcileStale" => Action::ReconcileStale(o, u(0)?),
        _ => return None,
    })
}

fn num_arr(v: &[u8]) -> Json {
    Json::Arr(v.iter().map(|x| Json::Num(i64::from(*x))).collect())
}

impl BucketView {
    fn to_json(&self) -> Json {
        let lease = self.lease.as_ref().map_or(Json::Null, |l| {
            Json::Obj(vec![
                ("epoch".into(), Json::Num(i64::from(l.epoch))),
                ("owner".into(), Json::Num(i64::from(l.owner))),
                ("deadline".into(), Json::Num(i64::from(l.deadline))),
                ("released".into(), Json::Bool(l.released)),
                ("etag".into(), Json::Num(i64::from(l.etag))),
            ])
        });
        let commits = self
            .commits
            .iter()
            .map(|c| {
                Json::Obj(vec![
                    ("slot".into(), Json::Num(i64::from(c.slot))),
                    ("kind".into(), Json::Str(c.kind.clone())),
                    ("epoch".into(), Json::Num(i64::from(c.epoch))),
                    ("owner".into(), Json::Num(i64::from(c.owner))),
                    ("names".into(), num_arr(&c.names)),
                    ("cut".into(), Json::Num(i64::from(c.cut))),
                ])
            })
            .collect();
        Json::Obj(vec![
            ("lease".into(), lease),
            ("commits".into(), Json::Arr(commits)),
            ("objects".into(), num_arr(&self.objects)),
        ])
    }

    fn from_json(j: &Json) -> Option<Self> {
        let int = |j: &Json, k: &str| j.get(k)?.as_i64();
        let byte = |j: &Json, k: &str| u8::try_from(int(j, k)?).ok();
        let lease = match j.get("lease")? {
            Json::Null => None,
            l => Some(LeaseView {
                epoch: byte(l, "epoch")?,
                owner: byte(l, "owner")?,
                deadline: i8::try_from(int(l, "deadline")?).ok()?,
                released: l.get("released")?.as_bool()?,
                etag: byte(l, "etag")?,
            }),
        };
        let bytes = |j: &Json| -> Option<Vec<u8>> {
            j.as_arr()?
                .iter()
                .map(|x| u8::try_from(x.as_i64()?).ok())
                .collect()
        };
        let commits = j
            .get("commits")?
            .as_arr()?
            .iter()
            .map(|c| {
                Some(CommitView {
                    slot: byte(c, "slot")?,
                    kind: c.get("kind")?.as_str()?.to_owned(),
                    epoch: byte(c, "epoch")?,
                    owner: byte(c, "owner")?,
                    names: bytes(c.get("names")?)?,
                    cut: byte(c, "cut")?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            lease,
            commits,
            objects: bytes(j.get("objects")?)?,
        })
    }
}

impl Trace {
    /// Replays `actions` from the initial state of `model`, recording the
    /// bucket after each step.
    ///
    /// # Errors
    /// `NotEnabled` when a step is not enabled where the replay stands.
    pub fn from_actions(model: &LunixModel, actions: &[Action]) -> Result<Self, TraceError> {
        let mut state = *model
            .init_states()
            .first()
            .ok_or(TraceError::Shape("model has no initial state"))?;
        let mut steps = Vec::with_capacity(actions.len());
        for (step, a) in actions.iter().enumerate() {
            state = model
                .next_state(&state, *a)
                .ok_or(TraceError::NotEnabled { step })?;
            let (actor, name, args) = action_parts(a);
            steps.push(Step {
                actor: actor.map_or_else(|| "env".to_owned(), |o| format!("o{o}")),
                action: name.to_owned(),
                args,
                bucket: bucket_view(&state),
            });
        }
        Ok(Self {
            config: config_name(model),
            steps,
        })
    }

    /// The trace of a checker path.
    ///
    /// # Errors
    /// As [`Trace::from_actions`].
    pub fn from_path(model: &LunixModel, path: &Path<State, Action>) -> Result<Self, TraceError> {
        let actions: Vec<Action> = path.clone().into_actions();
        Self::from_actions(model, &actions)
    }

    /// The compact JSON text.
    pub fn to_json(&self) -> String {
        let steps = self
            .steps
            .iter()
            .map(|s| {
                Json::Obj(vec![
                    ("actor".into(), Json::Str(s.actor.clone())),
                    ("action".into(), Json::Str(s.action.clone())),
                    (
                        "args".into(),
                        Json::Arr(s.args.iter().map(|a| Json::Num(*a)).collect()),
                    ),
                    ("bucket".into(), s.bucket.to_json()),
                ])
            })
            .collect();
        Json::Obj(vec![
            ("config".into(), Json::Str(self.config.clone())),
            ("steps".into(), Json::Arr(steps)),
        ])
        .to_text()
    }

    /// Reads the text [`Trace::to_json`] writes.
    ///
    /// # Errors
    /// `Json` for a syntax error, `Shape` for a missing or mistyped field.
    pub fn from_json(text: &str) -> Result<Self, TraceError> {
        let j = Json::parse(text)?;
        let config = j
            .get("config")
            .and_then(Json::as_str)
            .ok_or(TraceError::Shape("config"))?
            .to_owned();
        let steps = j
            .get("steps")
            .and_then(Json::as_arr)
            .ok_or(TraceError::Shape("steps"))?
            .iter()
            .map(|s| {
                Some(Step {
                    actor: s.get("actor")?.as_str()?.to_owned(),
                    action: s.get("action")?.as_str()?.to_owned(),
                    args: s
                        .get("args")?
                        .as_arr()?
                        .iter()
                        .map(Json::as_i64)
                        .collect::<Option<Vec<_>>>()?,
                    bucket: BucketView::from_json(s.get("bucket")?)?,
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(TraceError::Shape("step"))?;
        Ok(Self { config, steps })
    }

    /// The model actions of the steps.
    ///
    /// # Errors
    /// `UnknownAction` for a step that names no action.
    pub fn actions(&self) -> Result<Vec<Action>, TraceError> {
        self.steps
            .iter()
            .enumerate()
            .map(|(step, s)| {
                let actor = match s.actor.as_str() {
                    "env" => None,
                    a => a.strip_prefix('o').and_then(|n| n.parse::<u8>().ok()),
                };
                action_from_parts(actor, &s.action, &s.args)
                    .ok_or(TraceError::UnknownAction { step })
            })
            .collect()
    }

    /// Replays the trace on `model` and compares the bucket after every step.
    ///
    /// # Errors
    /// The first step that is not enabled or whose bucket differs.
    pub fn verify(&self, model: &LunixModel) -> Result<(), TraceError> {
        let replayed = Self::from_actions(model, &self.actions()?)?;
        for (step, (a, b)) in self.steps.iter().zip(replayed.steps.iter()).enumerate() {
            if a.bucket != b.bucket {
                return Err(TraceError::BucketDiffers { step });
            }
        }
        if self.steps.len() != replayed.steps.len() {
            return Err(TraceError::Shape("length"));
        }
        Ok(())
    }
}

fn config_name(model: &LunixModel) -> String {
    let base = if model.p.advisory { "steal" } else { "normal" };
    match model.p.mutant {
        Some(m) => format!("{base}+{}", m.name()),
        None => base.to_owned(),
    }
}
