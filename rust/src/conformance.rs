//! Conformance suite for [`Backend`] implementations (feature `conformance`).
//!
//! Every check maps to a rule in `spec/v2.md`. An implementation supplies a
//! [`CircuitBuilder`] for its circuit type and calls [`check_static`] and,
//! for backends that can execute locally, [`check_execution`].
//!
//! ```ignore
//! let mut report = check_static(&backend, &MyBuilder).await;
//! report.extend(check_execution(&backend, &MyBuilder).await);
//! report.assert_conforms(&[]);
//! ```
//!
//! # Offline by design
//!
//! [`check_static`] never submits a circuit that a conforming backend would
//! dispatch, so it is suitable for cloud backends without credentials. A
//! backend that breaks §3.3 rule 4 *would* dispatch: point it at an
//! unreachable endpoint when running in CI.
//!
//! # Known gaps
//!
//! [`Report::assert_conforms`] takes a list of check ids that are allowed to
//! fail. A listed check that passes is an error too, so the list cannot
//! outlive the gap it documents.

use std::collections::HashMap;
use std::fmt;

use crate::backend::{Backend, ValidationResult};
use crate::error::HalError;
use crate::job::JobStatus;

/// Spec version the checks are written against.
pub const SPEC_VERSION: &str = "2.3";

/// Gate name that no backend supports.
pub const UNSUPPORTED_GATE: &str = "hal_conformance_unsupported";

/// Shots used by checks that do not test the shot limit.
const SHOTS: u32 = 100;

/// Largest circuit the operation-limit check will build.
const MAX_BUILT_OPS: u32 = 1_000_000;

/// Builds test circuits in the implementation's own circuit type.
pub trait CircuitBuilder<C> {
    /// A circuit on `num_qubits` qubits that applies `gate` `repeat` times,
    /// starting at qubit 0, then measures qubit *i* into classical bit *i*
    /// for all qubits. Parameters, if any, are the builder's choice but must
    /// be valid on the backend.
    ///
    /// Return `None` if the circuit type cannot express `gate`.
    /// [`UNSUPPORTED_GATE`] should be built as a custom or opaque gate.
    fn circuit(&self, num_qubits: u32, gate: &str, repeat: u32) -> Option<C>;
}

/// Outcome of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The backend follows the rule.
    Pass,
    /// The backend breaks the rule.
    Fail(String),
    /// The rule does not apply or could not be tested.
    Skip(String),
}

/// One executed check.
#[derive(Debug, Clone)]
pub struct Check {
    /// Stable identifier, used in known-gap lists.
    pub id: &'static str,
    /// Spec section the check covers.
    pub rule: &'static str,
    /// What happened.
    pub outcome: Outcome,
}

/// Results for one backend.
#[derive(Debug, Clone)]
pub struct Report {
    /// Backend name.
    pub backend: String,
    /// Checks in execution order.
    pub checks: Vec<Check>,
}

impl Report {
    fn new(backend: &str) -> Self {
        Self {
            backend: backend.to_string(),
            checks: Vec::new(),
        }
    }

    fn push(&mut self, id: &'static str, rule: &'static str, outcome: Outcome) {
        self.checks.push(Check { id, rule, outcome });
    }

    /// Append the checks of another report.
    pub fn extend(&mut self, other: Report) {
        self.checks.extend(other.checks);
    }

    /// Differences between this report and full conformance, given the ids of
    /// checks that are known to fail. Empty means the backend conforms.
    pub fn problems(&self, known_gaps: &[&str]) -> Vec<String> {
        let mut problems = Vec::new();
        for check in &self.checks {
            let known = known_gaps.contains(&check.id);
            match &check.outcome {
                Outcome::Fail(msg) if !known => {
                    problems.push(format!("{} ({}): {msg}", check.id, check.rule));
                }
                Outcome::Pass if known => problems.push(format!(
                    "{}: listed as a known gap but passes; remove it from the list",
                    check.id
                )),
                _ => {}
            }
        }
        for id in known_gaps {
            if !self.checks.iter().any(|c| c.id == *id) {
                problems.push(format!("{id}: listed as a known gap but no such check ran"));
            }
        }
        problems
    }

    /// Print the report and panic unless the backend conforms.
    ///
    /// # Panics
    ///
    /// If [`Report::problems`] is not empty.
    pub fn assert_conforms(&self, known_gaps: &[&str]) {
        println!("{self}");
        let problems = self.problems(known_gaps);
        assert!(
            problems.is_empty(),
            "'{}' does not conform to HAL Contract v{SPEC_VERSION}:\n  - {}",
            self.backend,
            problems.join("\n  - ")
        );
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "HAL Contract v{SPEC_VERSION}: {}", self.backend)?;
        for c in &self.checks {
            let (mark, msg) = match &c.outcome {
                Outcome::Pass => ("pass", ""),
                Outcome::Fail(m) => ("FAIL", m.as_str()),
                Outcome::Skip(m) => ("skip", m.as_str()),
            };
            writeln!(f, "  {mark}  {:<32} {:<12} {msg}", c.id, c.rule)?;
        }
        Ok(())
    }
}

fn verdict(ok: bool, msg: impl FnOnce() -> String) -> Outcome {
    if ok {
        Outcome::Pass
    } else {
        Outcome::Fail(msg())
    }
}

/// First gate of the backend's gate set that the builder can express.
fn supported_circuit<C: Sync, B: Backend<C> + ?Sized>(
    backend: &B,
    builder: &(impl CircuitBuilder<C> + Sync),
    num_qubits: u32,
    repeat: u32,
) -> Option<C> {
    let gates = &backend.capabilities().gate_set;
    gates
        .single_qubit
        .iter()
        .find_map(|g| builder.circuit(num_qubits, g, repeat))
}

/// Checks that need neither network access nor execution.
///
/// Covers introspection (§3.3 rule 1, §4) and pre-flight validation
/// (§3.3 rules 3, 4 and 8).
pub async fn check_static<C: Sync, B: Backend<C> + ?Sized>(
    backend: &B,
    builder: &(impl CircuitBuilder<C> + Sync),
) -> Report {
    let mut report = Report::new(backend.name());
    let caps = backend.capabilities();

    report.push(
        "capabilities.cached",
        "§3.3 rule 1",
        verdict(std::ptr::eq(caps, backend.capabilities()), || {
            "two calls returned different objects".into()
        }),
    );
    report.push("capabilities.consistent", "§4.1-4.4", consistent(caps));

    // Rule 3: a circuit inside all limits is not Invalid.
    let small = supported_circuit(backend, builder, 1, 1);
    let outcome = match &small {
        None => Outcome::Skip("builder expresses no gate of the gate set".into()),
        Some(c) => match backend.validate(c, SHOTS.min(caps.max_shots)).await {
            Ok(ValidationResult::Invalid { reasons }) => {
                Outcome::Fail(format!("rejected a supported circuit: {reasons:?}"))
            }
            Ok(_) => Outcome::Pass,
            Err(e) => Outcome::Fail(format!("validate() failed: {e}")),
        },
    };
    report.push("validate.accepts_supported", "§3.3 rule 3", outcome);

    // Rule 3: qubit count.
    let too_wide = caps
        .num_qubits
        .checked_add(1)
        .and_then(|n| supported_circuit(backend, builder, n, 1));
    report.push(
        "validate.qubit_limit",
        "§3.3 rule 3",
        expect_invalid(backend, too_wide.as_ref(), SHOTS.min(caps.max_shots)).await,
    );

    // Rule 3: shot count.
    let over_shots = caps.max_shots.checked_add(1);
    let outcome = match over_shots {
        Some(shots) => expect_invalid(backend, small.as_ref(), shots).await,
        None => Outcome::Skip("max_shots is u32::MAX".into()),
    };
    report.push("validate.shot_limit", "§3.3 rule 3", outcome);

    // Rule 3: gate support. RequiresTranspilation is a legitimate answer.
    let outcome = match builder.circuit(1, UNSUPPORTED_GATE, 1) {
        None => Outcome::Skip("builder cannot express an unknown gate".into()),
        Some(c) => expect_not_valid(backend, &c, SHOTS.min(caps.max_shots)).await,
    };
    report.push("validate.gate_support", "§3.3 rule 3", outcome);

    // Rule 3: operation count, only if the backend sets a limit.
    let outcome = match caps.max_circuit_ops {
        None => Outcome::Skip("max_circuit_ops is not set".into()),
        Some(max) if max >= MAX_BUILT_OPS => Outcome::Skip(format!("limit {max} too large")),
        Some(max) => match supported_circuit(backend, builder, 1, max + 1) {
            None => Outcome::Skip("builder expresses no gate of the gate set".into()),
            Some(c) => expect_not_valid(backend, &c, SHOTS.min(caps.max_shots)).await,
        },
    };
    report.push("validate.op_limit", "§3.3 rule 3", outcome);

    // Rule 4: submit() validates and does not dispatch.
    let outcome = match &too_wide {
        None => Outcome::Skip("no circuit beyond the qubit limit".into()),
        Some(c) => match backend.submit(c, SHOTS.min(caps.max_shots)).await {
            Err(HalError::InvalidCircuit(_)) => Outcome::Pass,
            Err(e) => Outcome::Fail(format!("expected InvalidCircuit, got: {e:?}")),
            Ok(id) => Outcome::Fail(format!("dispatched an invalid circuit as job {id}")),
        },
    };
    report.push("submit.rejects_invalid", "§3.3 rule 4", outcome);

    // Rule 4 for shots. `InvalidShots` is the more specific §7 variant and is
    // what the reference mock returns, so both are accepted.
    let outcome = match (&small, over_shots) {
        (Some(c), Some(shots)) => match backend.submit(c, shots).await {
            Err(HalError::InvalidCircuit(_) | HalError::InvalidShots(_)) => Outcome::Pass,
            Err(e) => Outcome::Fail(format!(
                "expected InvalidShots or InvalidCircuit, got: {e:?}"
            )),
            Ok(id) => Outcome::Fail(format!("dispatched too many shots as job {id}")),
        },
        _ => Outcome::Skip("no circuit or shot count beyond the limit".into()),
    };
    report.push("submit.rejects_shots", "§3.3 rule 4", outcome);

    // Rule 8: unsupported parameters are refused, supported ones still pass
    // through validation. The circuit is invalid, so nothing is dispatched.
    let outcome = match &too_wide {
        None => Outcome::Skip("no circuit beyond the qubit limit".into()),
        Some(c) => {
            let params = HashMap::from([("theta".to_string(), 0.5)]);
            match backend
                .submit_with_parameters(c, SHOTS.min(caps.max_shots), &params)
                .await
            {
                Err(HalError::Unsupported(_) | HalError::InvalidCircuit(_)) => Outcome::Pass,
                Err(e) => Outcome::Fail(format!(
                    "expected Unsupported or InvalidCircuit, got: {e:?}"
                )),
                Ok(id) => Outcome::Fail(format!("dispatched an invalid circuit as job {id}")),
            }
        }
    };
    report.push("submit.parameters", "§3.3 rule 8", outcome);

    report
}

/// Checks that run a circuit. Only for noiseless local simulators whose gate
/// set contains `x`.
///
/// Covers the job lifecycle (§3.3 rule 5, §5) and results (§6).
pub async fn check_execution<C: Sync, B: Backend<C> + ?Sized>(
    backend: &B,
    builder: &(impl CircuitBuilder<C> + Sync),
) -> Report {
    let mut report = Report::new(backend.name());

    // X on qubit 0 of 2: every shot must read "01".
    let Some(circuit) = builder.circuit(2, "x", 1) else {
        report.push(
            "execute.completes",
            "§3.1",
            Outcome::Fail("builder cannot express `x`".into()),
        );
        return report;
    };
    let run = async {
        let id = backend.submit(&circuit, SHOTS).await?;
        let result = backend.wait(&id).await?;
        Ok::<_, HalError>((id, result))
    };
    let (id, result) = match run.await {
        Ok(done) => {
            report.push("execute.completes", "§3.1", Outcome::Pass);
            done
        }
        Err(e) => {
            report.push("execute.completes", "§3.1", Outcome::Fail(e.to_string()));
            return report;
        }
    };

    report.push(
        "result.shot_count",
        "§6.1",
        verdict(
            result.shots == SHOTS && result.counts.total_shots() == u64::from(SHOTS),
            || {
                format!(
                    "requested {SHOTS}, reported {}, counted {}",
                    result.shots,
                    result.counts.total_shots()
                )
            },
        ),
    );
    report.push(
        "result.bit_order",
        "§6.2",
        verdict(result.counts.get("01") == u64::from(SHOTS), || {
            format!(
                "x on qubit 0 of 2 must read \"01\" in every shot, got {:?}",
                result.counts.sorted()
            )
        }),
    );

    // Terminal states are final: a late cancel() must not rewrite history.
    let _ = backend.cancel(&id).await;
    let outcome = match backend.status(&id).await {
        Ok(JobStatus::Completed | JobStatus::ResultExpired) => Outcome::Pass,
        Ok(s) => Outcome::Fail(format!("completed job became '{s}' after cancel()")),
        Err(e) => Outcome::Fail(format!("status() failed: {e}")),
    };
    report.push("job.completed_is_final", "§5.1", outcome);

    report
}

async fn expect_invalid<C: Sync, B: Backend<C> + ?Sized>(
    backend: &B,
    circuit: Option<&C>,
    shots: u32,
) -> Outcome {
    let Some(circuit) = circuit else {
        return Outcome::Skip("test circuit cannot be built".into());
    };
    match backend.validate(circuit, shots).await {
        Ok(ValidationResult::Invalid { reasons }) => verdict(!reasons.is_empty(), || {
            "Invalid without a reason".to_string()
        }),
        Ok(other) => Outcome::Fail(format!("expected Invalid, got {other:?}")),
        Err(e) => Outcome::Fail(format!("validate() failed: {e}")),
    }
}

async fn expect_not_valid<C: Sync, B: Backend<C> + ?Sized>(
    backend: &B,
    circuit: &C,
    shots: u32,
) -> Outcome {
    match backend.validate(circuit, shots).await {
        Ok(ValidationResult::Valid) => {
            Outcome::Fail("expected Invalid or RequiresTranspilation, got Valid".into())
        }
        Ok(_) => Outcome::Pass,
        Err(e) => Outcome::Fail(format!("validate() failed: {e}")),
    }
}

fn consistent(caps: &crate::capability::Capabilities) -> Outcome {
    let mut wrong = Vec::new();
    if caps.name.is_empty() {
        wrong.push("empty name".to_string());
    }
    if caps.num_qubits == 0 {
        wrong.push("num_qubits is 0".into());
    }
    if caps.max_shots == 0 {
        wrong.push("max_shots is 0".into());
    }
    if caps.gate_set.single_qubit.is_empty() && caps.gate_set.two_qubit.is_empty() {
        wrong.push("empty gate set".into());
    }
    if let Some((a, b)) = caps
        .topology
        .edges
        .iter()
        .find(|(a, b)| a == b || *a >= caps.num_qubits || *b >= caps.num_qubits)
    {
        wrong.push(format!(
            "edge ({a}, {b}) is not a pair of distinct qubits below {}",
            caps.num_qubits
        ));
    }
    if let Some(noise) = &caps.noise_profile {
        for (field, value) in [
            ("single_qubit_fidelity", noise.single_qubit_fidelity),
            ("two_qubit_fidelity", noise.two_qubit_fidelity),
            ("readout_fidelity", noise.readout_fidelity),
        ] {
            if value.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
                wrong.push(format!("{field} outside 0..=1"));
            }
        }
    }
    verdict(wrong.is_empty(), || wrong.join("; "))
}
