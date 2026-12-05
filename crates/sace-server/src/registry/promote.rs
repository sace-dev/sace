use crate::adapter_pin::AdapterPin;
use crate::promote::{
    self, AdapterSpec, PromotedContainer, PromotionError, PromotionJournal, PromotionPlan,
};
use sace_engine::ObjectStore;
use sace_model::Commit;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::RepoRegistry;
use super::adapters::{spawn_adapters_checked, spawn_live_routers};
use super::persistence::{open_store, write_atomic};
use super::types::{RegistryError, validate_repo_id};

impl RepoRegistry {
    /// Reserve `repo_id` for one promotion so concurrent promotions of it are refused.
    pub(super) fn reserve_promotion(
        &self,
        repo_id: &str,
    ) -> Result<PromotionReservation<'_>, PromotionError> {
        let mut state = self.state();
        if !state.promoting.insert(repo_id.to_string()) {
            return Err(PromotionError::InProgress(repo_id.to_string()));
        }
        Ok(PromotionReservation {
            registry: self,
            repo_id: repo_id.to_string(),
        })
    }

    /// Settle `repo_id`'s promotion journal, if any (see [`PromotionJournal`]): roll FORWARD
    /// (persist its adapter set) when its commit is on `main`, else discard it. Returns whether a
    /// journal was rolled forward.
    pub fn recover_promotion(&self, repo_id: &str) -> Result<bool, PromotionError> {
        if !self.persist_metadata {
            return Ok(false);
        }
        let path = promote::journal_path(&self.config.data_dir, repo_id);
        let Some(journal) = promote::read_journal(&path)? else {
            return Ok(false);
        };
        let Some(entry) = self.get_entry(repo_id) else {
            // Unregistered since: nothing to reconcile.
            promote::remove_journal(&path)?;
            return Ok(false);
        };
        let store = open_store(&entry, 4).map_err(|e| PromotionError::Store(e.to_string()))?;
        let landed = promote::ref_contains(
            &store,
            promote::PROMOTION_REF,
            &journal.commit_id,
            journal.seq,
        )?;
        drop(store);
        if landed {
            self.set_adapters(repo_id, journal.adapters, journal.pins)?;
        }
        promote::remove_journal(&path)?;
        Ok(landed)
    }

    /// Replace `repo_id`'s persisted adapter set (`registry.json`, atomically). `pins` override
    /// the entry's pins per language; pins of languages no longer in `adapters` are dropped (an
    /// older journal without pins keeps the existing ones).
    pub(super) fn set_adapters(
        &self,
        repo_id: &str,
        adapters: Vec<AdapterSpec>,
        pins: BTreeMap<String, AdapterPin>,
    ) -> Result<(), PromotionError> {
        let mut state = self.state();
        let Some(entry) = state.entries.get_mut(repo_id) else {
            return Err(PromotionError::RepoNotFound(repo_id.to_string()));
        };
        let mut next_pins = entry.pins.clone();
        next_pins.extend(pins);
        next_pins.retain(|language, _| adapters.iter().any(|(l, _)| l == language));
        let previous = (
            std::mem::replace(&mut entry.adapters, adapters),
            std::mem::replace(&mut entry.pins, next_pins),
        );
        if let Err(e) = self.persist(&mut state) {
            if let Some(entry) = state.entries.get_mut(repo_id) {
                (entry.adapters, entry.pins) = previous;
            }
            return Err(PromotionError::Registry(e.to_string()));
        }
        Ok(())
    }

    /// Atomic live adapter promotion (`POST /v1/repos/{repo}/adapters`,
    /// `sace-server repo add-adapter`); see [`crate::promote`].
    ///
    /// Order (each step fail-closed, nothing mutated before step 5):
    /// 1. reserve the repo, open (and pin) its handle, reject already-registered languages;
    /// 2. spawn the new adapter(s) alone (rooted at a private scratch dir) and the full
    ///    post-promotion routers (guard + one per compiler worker), probing every sidecar;
    /// 3. when `promote`: [`promote::plan_promotion`] against `main` (byte-exact gate);
    /// 4. journal the commit id, then land ONE commit on `main` through the repo's writer
    ///    connection ([`promote::commit_promotion`]);
    /// 5. persist `registry.json`, hot-swap the handle's routers, remove the journal.
    pub fn add_adapters(
        &self,
        repo_id: &str,
        request: AddAdaptersRequest,
    ) -> Result<AddAdaptersOutcome, PromotionError> {
        validate_repo_id(repo_id)
            .map_err(|_| PromotionError::InvalidRepoId(repo_id.to_string()))?;
        if request.adapters.is_empty() {
            return Err(PromotionError::NoAdapters);
        }
        let _reservation = self.reserve_promotion(repo_id)?;
        self.recover_promotion(repo_id)?;
        let handle = self.open_or_get(repo_id).map_err(|e| match e {
            RegistryError::NotFound(id) => PromotionError::RepoNotFound(id),
            other => PromotionError::Registry(other.to_string()),
        })?;
        let existing = handle.adapter_specs();
        promote::check_new_languages(repo_id, &existing, &request.adapters)?;
        // The byte-exact gate below already runs the pinned copies of the new adapters.
        let mut request = request;
        let mut new_pins = BTreeMap::new();
        self.pin_specs(&mut request.adapters, &mut new_pins)
            .map_err(|e| PromotionError::Failed {
                path: format!("adapter:{}", join_languages_of(&request.adapters)),
                reason: e.to_string(),
            })?;
        let new_languages: BTreeSet<String> =
            request.adapters.iter().map(|(l, _)| l.clone()).collect();
        let mut combined = existing;
        combined.extend(request.adapters.iter().cloned());

        let scratch = create_promote_scratch(repo_id)?;
        let spawn_failed = |e: RegistryError| PromotionError::Failed {
            path: format!("adapter:{}", join_languages(&new_languages)),
            reason: e.to_string(),
        };
        let added = spawn_adapters_checked(&request.adapters, Some(scratch.path()), true)
            .map_err(spawn_failed)?;
        let root = handle.entry.repo_root.clone();
        let (routers, workers) = spawn_live_routers(
            &combined,
            root.as_deref(),
            handle.adapter_cache_dir(),
            handle.worker_count(),
            handle.layout(),
        )
        .map_err(spawn_failed)?;

        let plan: Option<PromotionPlan> = if request.promote {
            match handle.store().get_ref(promote::PROMOTION_REF) {
                Ok(head_id) => {
                    let store_err =
                        |e: sace_engine::StoreError| PromotionError::Store(e.to_string());
                    let commit = handle.store().get_commit(&head_id).map_err(store_err)?;
                    let snapshot = handle
                        .store()
                        .get_snapshot(&commit.snapshot_id)
                        .map_err(store_err)?;
                    Some(promote::plan_promotion(
                        (commit, snapshot),
                        routers.guard.as_ref(),
                        added.as_ref(),
                        &new_languages,
                        scratch.path(),
                    )?)
                }
                // No `main` yet: nothing to promote.
                Err(_) => None,
            }
        } else {
            None
        };
        drop(added);

        let journal_path = promote::journal_path(&self.config.data_dir, repo_id);
        let mut commit_id = None;
        let mut promoted: Vec<PromotedContainer> = Vec::new();
        let mut symbols_created = 0;
        if let Some(plan) = plan.filter(|p| !p.is_empty()) {
            let message = format!(
                "promote adapters {} on `{}`: {} container(s) re-parsed byte-exact",
                join_languages(&new_languages),
                promote::PROMOTION_REF,
                plan.promoted.len()
            );
            let persist = self.persist_metadata;
            let adapters_after = combined.clone();
            let pins_after = new_pins.clone();
            let mut intended: Option<Commit> = None;
            let now = self.clock.now_ms();
            let landed = handle.mcp().with_writer_store(|store| {
                let mut journal = |commit: &Commit| -> Result<(), PromotionError> {
                    intended = Some(commit.clone());
                    if !persist {
                        return Ok(());
                    }
                    let record = PromotionJournal {
                        version: promote::JOURNAL_FORMAT_VERSION,
                        repo_id: repo_id.to_string(),
                        adapters: adapters_after.clone(),
                        commit_id: commit.commit_id.clone(),
                        seq: commit.seq,
                        pins: pins_after.clone(),
                    };
                    let bytes = serde_json::to_vec_pretty(&record)
                        .map_err(|e| PromotionError::Registry(e.to_string()))?;
                    write_atomic(&journal_path, &bytes)
                        .map_err(|e| PromotionError::Registry(e.to_string()))
                };
                let result = promote::commit_promotion(
                    store,
                    &plan,
                    &request.agent_id,
                    &message,
                    Some(now),
                    &mut journal,
                );
                match (result, intended.take()) {
                    (Ok(commit), _) => Ok(commit),
                    // The store reported a failure: trust `main` itself, not the error. A
                    // commit that did reach `main` is kept (and rolled forward below).
                    (Err(e), Some(commit))
                        if promote::ref_contains(
                            &*store,
                            promote::PROMOTION_REF,
                            &commit.commit_id,
                            commit.seq,
                        )
                        .unwrap_or(false) =>
                    {
                        eprintln!(
                            "sace-server: promotion commit `{}` landed despite: {e}",
                            commit.commit_id
                        );
                        Ok(commit)
                    }
                    (Err(e), _) => Err(e),
                }
            });
            let landed = match landed {
                Ok(commit) => commit,
                Err(e) => {
                    // Nothing landed (`main` does not contain it): drop the intent.
                    promote::remove_journal(&journal_path)?;
                    return Err(e);
                }
            };
            commit_id = Some(landed.commit_id.clone());
            symbols_created = plan.symbols_created();
            promoted = plan.promoted;
            handle.events().publish(crate::events::RepoEvent::commit(
                &landed.commit_id,
                &request.agent_id,
                landed.written_symbols.iter().cloned().collect(),
            ));
        }
        // The journal (if any) still records the landed commit: a failure here is rolled
        // forward on the next start.
        self.set_adapters(repo_id, combined.clone(), new_pins)?;
        handle.install_tracked_routers(routers, combined.clone(), workers);
        promote::remove_journal(&journal_path)?;
        Ok(AddAdaptersOutcome {
            repo_id: repo_id.to_string(),
            adapters_added: request.adapters,
            adapters: combined,
            promoted_containers: promoted,
            symbols_created,
            commit_id,
        })
    }
}

/// Request of [`RepoRegistry::add_adapters`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddAdaptersRequest {
    /// Parsed specs ([`promote::parse_adapter_specs`]).
    pub adapters: Vec<AdapterSpec>,
    /// Promote matching containers on `main` in place (default `true`).
    pub promote: bool,
    /// Author of the promotion commit.
    pub agent_id: String,
}

/// Result of a successful [`RepoRegistry::add_adapters`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddAdaptersOutcome {
    pub repo_id: String,
    pub adapters_added: Vec<AdapterSpec>,
    /// The repo's full adapter set now (persisted and live).
    pub adapters: Vec<AdapterSpec>,
    pub promoted_containers: Vec<PromotedContainer>,
    pub symbols_created: usize,
    /// The promotion commit on `main` (`None` when nothing was promoted).
    pub commit_id: Option<String>,
}

pub(super) fn join_languages(languages: &BTreeSet<String>) -> String {
    languages.iter().cloned().collect::<Vec<_>>().join(",")
}

pub(super) fn join_languages_of(adapters: &[AdapterSpec]) -> String {
    join_languages(&adapters.iter().map(|(l, _)| l.clone()).collect())
}

/// One adapter of [`RepoRegistry::repin_adapters`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepinOutcome {
    pub language: String,
    /// The pin it ran before (`None`: it was unpinned).
    pub previous_hash: Option<String>,
    pub hash: String,
    pub bundle: PathBuf,
    /// `false` when the source still matched the existing pin (nothing changed).
    pub changed: bool,
}

/// Bounded retries of an open that raced an adapter-set change ([`RegistryError::Stale`]).
pub(super) const MAX_STALE_REOPENS: usize = 3;

/// Releases a promotion reservation on every exit path.
pub(super) struct PromotionReservation<'a> {
    registry: &'a RepoRegistry,
    repo_id: String,
}

impl Drop for PromotionReservation<'_> {
    fn drop(&mut self) {
        self.registry.state().promoting.remove(&self.repo_id);
    }
}

/// Private (`0700`) scratch directory of one promotion, removed on drop.
pub(super) fn create_promote_scratch(
    repo_id: &str,
) -> Result<sace_host::ScratchDir, PromotionError> {
    sace_host::ScratchDir::new(&format!("sace-promote-{repo_id}"))
        .map_err(|e| PromotionError::Registry(format!("scratch `{repo_id}`: {e}")))
}
