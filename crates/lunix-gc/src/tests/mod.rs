//! Tests over the testkit fakes (plan M17.A gate). `tests/` of the crate is
//! M17.B's; these live in the library so they can drive the private state.

mod batch;
mod budget;
mod crash;
mod equivalence;
mod expedite;
mod footercache;
mod headroom;
mod liveness;
mod mutate;
mod oracle;
mod orphandeps;
mod pgrace;
mod pipeline;
mod propose;
mod recheck;
mod refs;
mod resolve_batch;
mod review;
mod scale;
mod scenarios;
pub(crate) mod sim;
mod stale_batch;
mod toy;
mod units;
