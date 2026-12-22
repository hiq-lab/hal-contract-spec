//! The suite must accept a correct backend and catch each kind of defect.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use hal_contract::conformance::{CircuitBuilder, Outcome, Report, check_execution, check_static};
use hal_contract::{
    Backend, BackendAvailability, Capabilities, Counts, ExecutionResult, HalError, HalResult,
    JobId, JobStatus, ValidationResult,
};

struct Circuit {
    num_qubits: u32,
    gates: Vec<String>,
}

struct Builder;

impl CircuitBuilder<Circuit> for Builder {
    fn circuit(&self, num_qubits: u32, gate: &str, repeat: u32) -> Option<Circuit> {
        Some(Circuit {
            num_qubits,
            gates: vec![gate.to_string(); repeat as usize],
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Defect {
    None,
    IgnoresQubits,
    IgnoresShots,
    IgnoresGates,
    IgnoresOps,
    SubmitSkipsValidate,
    ReversedBits,
    LosesShots,
    CancelRewritesHistory,
    BadTopology,
}

struct Mock {
    caps: Capabilities,
    defect: Defect,
    jobs: Mutex<HashMap<String, (JobStatus, ExecutionResult)>>,
}

impl Mock {
    fn new(defect: Defect) -> Self {
        let mut caps = Capabilities::simulator(4);
        caps.max_circuit_ops = Some(50);
        if defect == Defect::BadTopology {
            caps.topology.edges.push((0, 4));
        }
        Self {
            caps,
            defect,
            jobs: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl Backend<Circuit> for Mock {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    async fn availability(&self) -> HalResult<BackendAvailability> {
        Ok(BackendAvailability::always_available())
    }

    async fn validate(&self, c: &Circuit, shots: u32) -> HalResult<ValidationResult> {
        let mut reasons = Vec::new();
        if c.num_qubits > self.caps.num_qubits && self.defect != Defect::IgnoresQubits {
            reasons.push("too many qubits".to_string());
        }
        if shots > self.caps.max_shots && self.defect != Defect::IgnoresShots {
            reasons.push("too many shots".to_string());
        }
        if c.gates.iter().any(|g| !self.caps.gate_set.contains(g))
            && self.defect != Defect::IgnoresGates
        {
            reasons.push("unsupported gate".to_string());
        }
        if self
            .caps
            .max_circuit_ops
            .is_some_and(|m| c.gates.len() > m as usize)
            && self.defect != Defect::IgnoresOps
        {
            reasons.push("too many operations".to_string());
        }
        Ok(if reasons.is_empty() {
            ValidationResult::Valid
        } else {
            ValidationResult::Invalid { reasons }
        })
    }

    async fn submit(&self, c: &Circuit, shots: u32) -> HalResult<JobId> {
        if self.defect != Defect::SubmitSkipsValidate {
            if let ValidationResult::Invalid { reasons } = self.validate(c, shots).await? {
                return Err(HalError::InvalidCircuit(reasons.join("; ")));
            }
        }
        let key = if self.defect == Defect::ReversedBits {
            "10"
        } else {
            "01"
        };
        let counted = if self.defect == Defect::LosesShots {
            shots - 1
        } else {
            shots
        };
        let mut counts = Counts::new();
        counts.insert(key, counted.into());
        let mut jobs = self.jobs.lock().unwrap();
        let id = format!("job-{}", jobs.len());
        jobs.insert(
            id.clone(),
            (JobStatus::Completed, ExecutionResult::new(counts, shots)),
        );
        Ok(JobId::new(id))
    }

    async fn status(&self, id: &JobId) -> HalResult<JobStatus> {
        let jobs = self.jobs.lock().unwrap();
        jobs.get(&id.0)
            .map(|j| j.0.clone())
            .ok_or_else(|| HalError::JobNotFound(id.0.clone()))
    }

    async fn result(&self, id: &JobId) -> HalResult<ExecutionResult> {
        let jobs = self.jobs.lock().unwrap();
        jobs.get(&id.0)
            .map(|j| j.1.clone())
            .ok_or_else(|| HalError::JobNotFound(id.0.clone()))
    }

    async fn cancel(&self, id: &JobId) -> HalResult<()> {
        if self.defect == Defect::CancelRewritesHistory {
            self.jobs.lock().unwrap().get_mut(&id.0).unwrap().0 = JobStatus::Cancelled;
        }
        Ok(())
    }
}

async fn run(defect: Defect) -> Report {
    let mock = Mock::new(defect);
    let mut report = check_static(&mock, &Builder).await;
    report.extend(check_execution(&mock, &Builder).await);
    report
}

fn failed(report: &Report) -> Vec<&'static str> {
    report
        .checks
        .iter()
        .filter(|c| matches!(c.outcome, Outcome::Fail(_)))
        .map(|c| c.id)
        .collect()
}

#[tokio::test]
async fn correct_backend_passes_every_check() {
    let report = run(Defect::None).await;
    report.assert_conforms(&[]);
    assert!(report.checks.iter().all(|c| c.outcome == Outcome::Pass));
}

#[tokio::test]
async fn each_defect_is_caught() {
    for (defect, expected) in [
        (Defect::IgnoresQubits, "validate.qubit_limit"),
        (Defect::IgnoresShots, "validate.shot_limit"),
        (Defect::IgnoresGates, "validate.gate_support"),
        (Defect::IgnoresOps, "validate.op_limit"),
        (Defect::SubmitSkipsValidate, "submit.rejects_invalid"),
        (Defect::SubmitSkipsValidate, "submit.rejects_shots"),
        (Defect::ReversedBits, "result.bit_order"),
        (Defect::LosesShots, "result.shot_count"),
        (Defect::CancelRewritesHistory, "job.completed_is_final"),
        (Defect::BadTopology, "capabilities.consistent"),
    ] {
        let failed_checks = failed(&run(defect).await);
        assert!(
            failed_checks.contains(&expected),
            "{expected}: {failed_checks:?}"
        );
    }
}

#[tokio::test]
async fn known_gaps_are_strict() {
    let broken = run(Defect::IgnoresGates).await;
    assert!(broken.problems(&["validate.gate_support"]).is_empty());
    assert_eq!(broken.problems(&[]).len(), 1);
    // A gap that is fixed, or misspelled, must be removed from the list.
    let correct = run(Defect::None).await;
    assert_eq!(correct.problems(&["validate.gate_support"]).len(), 1);
    assert_eq!(correct.problems(&["no.such_check"]).len(), 1);
}
