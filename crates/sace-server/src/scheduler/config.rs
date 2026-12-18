//! Operator knobs of the lane scheduler read from the server environment: the static
//! `MemoryBudget` (`SACE_MEMORY_BUDGET_MB`, the env form of `serve --memory-budget-mb`) and the
//! per-[`TestClass`] `run_tests` reservations (`SACE_TEST_WEIGHT_{CARGO,JVM,LIGHT}_MB`).
//!
//! These only change the PARAMETERS of Model 27 (`MAX_MEM_BUDGET` and the test weights); the
//! admission rule (`used + weight <= limit`, refused at once otherwise) is unchanged.

use super::{
    CARGO_TEST_WEIGHT_MB, JVM_TEST_WEIGHT_MB, LIGHT_TEST_WEIGHT_MB, LaneScheduler, TestClass,
    run_tests_class_with,
};
use serde_json::Value;

/// Env form of `serve --memory-budget-mb` (the flag wins when both are set).
pub const MEMORY_BUDGET_ENV: &str = "SACE_MEMORY_BUDGET_MB";

/// Reservation of a [`TestClass::Cargo`] `run_tests` job, MiB.
pub const CARGO_TEST_WEIGHT_ENV: &str = "SACE_TEST_WEIGHT_CARGO_MB";

/// Reservation of a [`TestClass::Jvm`] `run_tests` job, MiB.
pub const JVM_TEST_WEIGHT_ENV: &str = "SACE_TEST_WEIGHT_JVM_MB";

/// Reservation of a [`TestClass::Light`] `run_tests` job, MiB.
pub const LIGHT_TEST_WEIGHT_ENV: &str = "SACE_TEST_WEIGHT_LIGHT_MB";

/// Largest accepted test weight (1 TiB); larger values are clamped. The scheduler additionally
/// clamps every reservation to its static budget, so one job can always run alone.
pub const MAX_TEST_WEIGHT_MB: u64 = 1 << 20;

/// Per-[`TestClass`] `run_tests` reservations of a [`super::LaneScheduler`], MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestWeights {
    pub cargo_mb: u64,
    pub jvm_mb: u64,
    pub light_mb: u64,
}

impl Default for TestWeights {
    /// The built-in weights ([`CARGO_TEST_WEIGHT_MB`], [`JVM_TEST_WEIGHT_MB`],
    /// [`LIGHT_TEST_WEIGHT_MB`]).
    fn default() -> Self {
        Self {
            cargo_mb: CARGO_TEST_WEIGHT_MB,
            jvm_mb: JVM_TEST_WEIGHT_MB,
            light_mb: LIGHT_TEST_WEIGHT_MB,
        }
    }
}

impl TestWeights {
    /// The reservation of `class`, MiB.
    pub const fn weight_mb(&self, class: TestClass) -> u64 {
        match class {
            TestClass::Cargo => self.cargo_mb,
            TestClass::Jvm => self.jvm_mb,
            TestClass::Light => self.light_mb,
        }
    }

    /// Read the weights through `get` (the process environment in production): an unset or
    /// blank variable keeps the built-in weight; a value must be a positive integer of MiB (`_`
    /// separators allowed) and is clamped to [`MAX_TEST_WEIGHT_MB`]; anything else is an error
    /// naming the variable, so a typo fails `serve` at startup instead of being ignored.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let defaults = Self::default();
        let weight = |key: &str, default: u64| -> Result<u64, String> {
            let configured = positive_mib(key, get(key))?;
            Ok(configured.map_or(default, |mb| mb.min(MAX_TEST_WEIGHT_MB)))
        };
        Ok(Self {
            cargo_mb: weight(CARGO_TEST_WEIGHT_ENV, defaults.cargo_mb)?,
            jvm_mb: weight(JVM_TEST_WEIGHT_ENV, defaults.jvm_mb)?,
            light_mb: weight(LIGHT_TEST_WEIGHT_ENV, defaults.light_mb)?,
        })
    }
}

impl LaneScheduler {
    /// [`super::run_tests_class`] ranked by THIS scheduler's weights: a `commands` batch
    /// reserves its heaviest configured class, whatever the built-in order.
    pub fn run_tests_class(&self, args: &Value, is_cargo: bool) -> TestClass {
        run_tests_class_with(args, is_cargo, &self.test_weights)
    }
}

/// [`MEMORY_BUDGET_ENV`] read through `get`: `None` when unset or blank (auto-detect), else a
/// positive integer of MiB (`_` separators allowed), else an error naming the variable.
pub fn memory_budget_from_lookup(
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<u64>, String> {
    positive_mib(MEMORY_BUDGET_ENV, get(MEMORY_BUDGET_ENV))
}

fn positive_mib(key: &str, raw: Option<String>) -> Result<Option<u64>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.replace('_', "").parse::<u64>() {
        Ok(mb) if mb > 0 => Ok(Some(mb)),
        _ => Err(format!(
            "{key} must be a positive number of MiB, got `{raw}`"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CARGO_TEST_WEIGHT_ENV, JVM_TEST_WEIGHT_ENV, LIGHT_TEST_WEIGHT_ENV, MAX_TEST_WEIGHT_MB,
        MEMORY_BUDGET_ENV, TestWeights, memory_budget_from_lookup,
    };
    use crate::scheduler::{LaneScheduler, RejectReason, TestClass};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn scheduler_config_defaults_match_builtin_weights() {
        let weights = TestWeights::from_lookup(lookup(&[])).unwrap();
        assert_eq!(weights, TestWeights::default());
        for class in [TestClass::Cargo, TestClass::Jvm, TestClass::Light] {
            assert_eq!(weights.weight_mb(class), class.weight_mb());
        }
        let blank = TestWeights::from_lookup(lookup(&[(CARGO_TEST_WEIGHT_ENV, "  ")])).unwrap();
        assert_eq!(blank, TestWeights::default());
        assert_eq!(memory_budget_from_lookup(lookup(&[])), Ok(None));
        assert_eq!(
            memory_budget_from_lookup(lookup(&[(MEMORY_BUDGET_ENV, "")])),
            Ok(None)
        );
    }

    #[test]
    fn scheduler_config_parses_and_clamps_weights() {
        let weights = TestWeights::from_lookup(lookup(&[
            (CARGO_TEST_WEIGHT_ENV, " 1_024 "),
            (JVM_TEST_WEIGHT_ENV, "99999999999"),
            (LIGHT_TEST_WEIGHT_ENV, "64"),
        ]))
        .unwrap();
        assert_eq!(weights.cargo_mb, 1024);
        assert_eq!(weights.jvm_mb, MAX_TEST_WEIGHT_MB);
        assert_eq!(weights.light_mb, 64);
        assert_eq!(
            memory_budget_from_lookup(lookup(&[(MEMORY_BUDGET_ENV, "16_384")])),
            Ok(Some(16_384))
        );
    }

    #[test]
    fn scheduler_config_rejects_invalid_values() {
        for bad in ["0", "-5", "2GiB", "abc"] {
            let err = TestWeights::from_lookup(lookup(&[(JVM_TEST_WEIGHT_ENV, bad)])).unwrap_err();
            assert!(err.contains(JVM_TEST_WEIGHT_ENV), "{err}");
            let err = memory_budget_from_lookup(lookup(&[(MEMORY_BUDGET_ENV, bad)])).unwrap_err();
            assert!(err.contains(MEMORY_BUDGET_ENV), "{err}");
        }
    }

    /// Configured weights drive admission: four 1 GiB Cargo tests fit a 4 GiB budget where only
    /// two built-in (2 GiB) ones would, and the fifth is still refused at once (`budget_full`).
    #[test]
    fn scheduler_config_weights_drive_test_admission() {
        let weights = TestWeights {
            cargo_mb: 1024,
            ..TestWeights::default()
        };
        let s = Arc::new(LaneScheduler::new(4096, 1).with_test_weights(weights));
        assert_eq!(s.test_weights(), weights);
        let held: Vec<_> = (0..4)
            .map(|_| s.try_admit_test(TestClass::Cargo).unwrap())
            .collect();
        assert!(held.iter().all(|permit| permit.weight_mb() == 1024));
        assert_eq!(s.snapshot().used_mb, 4096);
        let refused = s.try_admit_test(TestClass::Cargo).unwrap_err();
        assert_eq!(refused.reason, RejectReason::BudgetFull);
        assert!(crate::scheduler::try_admit_queued_test(&s, TestClass::Cargo).is_none());
        drop(held);
        let queued = crate::scheduler::try_admit_queued_test(&s, TestClass::Cargo).unwrap();
        assert_eq!(queued.weight_mb(), 1024);

        let builtin = Arc::new(LaneScheduler::new(4096, 1));
        let _a = builtin.try_admit_test(TestClass::Cargo).unwrap();
        let _b = builtin.try_admit_test(TestClass::Cargo).unwrap();
        assert!(builtin.try_admit_test(TestClass::Cargo).is_err());
    }

    /// A `commands` batch reserves its heaviest CONFIGURED class: with Cargo configured above
    /// JVM, `cargo test` + `gradle test` is Cargo (the built-in order would pick Jvm).
    #[test]
    fn scheduler_config_batch_class_follows_configured_weights() {
        let batch = serde_json::json!({"commands": [["cargo", "test"], ["gradle", "test"]]});
        assert_eq!(
            crate::scheduler::run_tests_class(&batch, false),
            TestClass::Jvm
        );
        let weights = TestWeights {
            cargo_mb: 4096,
            jvm_mb: 512,
            light_mb: 256,
        };
        let s = Arc::new(LaneScheduler::new(8192, 1).with_test_weights(weights));
        assert_eq!(s.run_tests_class(&batch, false), TestClass::Cargo);
        let permit = s.try_admit_test(s.run_tests_class(&batch, false)).unwrap();
        assert_eq!(permit.weight_mb(), 4096);
        let default = Arc::new(LaneScheduler::new(8192, 1));
        assert_eq!(default.run_tests_class(&batch, false), TestClass::Jvm);
        let light = serde_json::json!({"commands": [["pytest"]]});
        assert_eq!(s.run_tests_class(&light, false), TestClass::Light);
    }

    /// A weight above the static budget is clamped to it, so one job can still run alone.
    #[test]
    fn scheduler_config_weight_above_budget_still_admits_one_job() {
        let weights = TestWeights {
            jvm_mb: MAX_TEST_WEIGHT_MB,
            ..TestWeights::default()
        };
        let s = Arc::new(LaneScheduler::new(2048, 1).with_test_weights(weights));
        let only = s.try_admit_test(TestClass::Jvm).unwrap();
        assert_eq!(only.weight_mb(), 2048);
        assert_eq!(
            s.try_admit_test(TestClass::Light).unwrap_err().reason,
            RejectReason::BudgetFull
        );
    }
}
