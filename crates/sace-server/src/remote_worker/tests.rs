#[cfg(test)]
mod pki_fixture {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use std::path::PathBuf;

    pub(super) struct TestPki {
        pub(super) scratch: sace_host::ScratchDir,
        pub(super) ca_pem: PathBuf,
        pub(super) other_ca_pem: PathBuf,
        pub(super) cert_pem: PathBuf,
        pub(super) key_pem: PathBuf,
    }

    pub(super) fn generate_test_pki(sans: Vec<String>) -> TestPki {
        let ca_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

        let leaf_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let leaf_cert = CertificateParams::new(sans)
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();

        let other_ca_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut other_ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        other_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let other_ca_cert = other_ca_params.self_signed(&other_ca_key).unwrap();

        let scratch = sace_host::ScratchDir::new("sace-remote-worker-tls").unwrap();
        let ca_pem = scratch.path().join("ca.pem");
        let other_ca_pem = scratch.path().join("other-ca.pem");
        let cert_pem = scratch.path().join("server.pem");
        let key_pem = scratch.path().join("server.key");
        std::fs::write(&ca_pem, ca_cert.pem()).unwrap();
        std::fs::write(&other_ca_pem, other_ca_cert.pem()).unwrap();
        std::fs::write(&cert_pem, leaf_cert.pem()).unwrap();
        std::fs::write(&key_pem, leaf_key.serialize_pem()).unwrap();
        TestPki {
            scratch,
            ca_pem,
            other_ca_pem,
            cert_pem,
            key_pem,
        }
    }
}

#[cfg(test)]
mod fixture {
    use super::super::{RemoteCompilerAdapter, RemoteWorkerPool};
    use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode};
    use sace_model::{
        Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
        SymbolVersion,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A body `BAD` fails validation; counts the validations it ran.
    #[derive(Debug, Default)]
    pub(super) struct Probe {
        pub(super) validations: AtomicUsize,
    }

    impl LanguageAdapter for Probe {
        fn language(&self) -> &'static str {
            "test"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::StaticSound
        }
        fn compute_derived_writes(
            &self,
            _snapshot: &Snapshot,
            _writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
            CompatClass::Identical
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            overlay: &Snapshot,
            to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            self.validations.fetch_add(1, Ordering::SeqCst);
            let diags: Vec<Diagnostic> = to_check
                .iter()
                .filter(|id| overlay.symbols.get(*id).is_some_and(|sv| sv.body == "BAD"))
                .map(|id| Diagnostic {
                    symbol_id: id.clone(),
                    line: 1,
                    message: "syntax error".into(),
                    suggestion: None,
                })
                .collect();
            if diags.is_empty() { Ok(()) } else { Err(diags) }
        }
        fn project_container(
            &self,
            _snapshot: &Snapshot,
            _container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("unsupported".into())
        }
    }

    pub(super) fn snapshot(body: &str) -> Snapshot {
        let mut sv = SymbolVersion {
            symbol_id: "f".into(),
            alive: true,
            language: "test".into(),
            kind: "function".into(),
            display_name: "f".into(),
            namespace: "value".into(),
            container_id: "lib".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("test", "fn()"),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        let mut ctr = Container::new("lib", "test", "module", "lib.test", false);
        ctr.members = vec!["f".into()];
        ctr.rehash();
        Snapshot::from_maps(
            BTreeMap::from([("f".to_string(), sv)]),
            BTreeMap::from([("lib".to_string(), ctr)]),
        )
    }

    pub(super) async fn remote_validate(
        adapter: Arc<RemoteCompilerAdapter>,
        snap: Snapshot,
    ) -> Result<(), Vec<Diagnostic>> {
        let check = BTreeSet::from(["f".to_string()]);
        tokio::task::spawn_blocking(move || adapter.validate_scoped(&snap, &check))
            .await
            .unwrap()
    }

    pub(super) fn http_pool(addr: &str, token: &str, generation: u64) -> Arc<RemoteWorkerPool> {
        Arc::new(
            RemoteWorkerPool::new(
                &[format!("http://{addr}")],
                token,
                generation,
                Duration::from_secs(5),
            )
            .unwrap(),
        )
    }
}

#[cfg(test)]
mod config_tests {
    use super::super::{RemoteWorkerError, RemoteWorkerPool, token_matches};
    use super::pki_fixture::generate_test_pki;
    use std::time::Duration;

    #[test]
    fn worker_urls_tokens_and_pools_are_validated() {
        assert!(token_matches("secret", "secret"));
        assert!(!token_matches("secret", "secreT"));
        assert!(!token_matches("secret", "secret-longer"));
        assert!(!token_matches("", ""));

        let pki = generate_test_pki(vec!["localhost".into()]);
        let https = RemoteWorkerPool::with_ca(
            &["https://worker.internal:9000/".to_string()],
            "t",
            1,
            Duration::from_secs(1),
            Some(&pki.ca_pem),
        )
        .unwrap();
        assert_eq!(https.endpoints(), &["https://worker.internal:9000"]);

        let default_port = RemoteWorkerPool::with_ca(
            &["https://worker.internal".to_string()],
            "t",
            1,
            Duration::from_secs(1),
            Some(&pki.ca_pem),
        )
        .unwrap();
        assert_eq!(default_port.endpoints(), &["https://worker.internal"]);

        for bad_url in [
            "ftp://worker:9000",
            "worker:9000",
            "https://user:pass@worker:9000",
            "https://worker:9000/v1/worker",
            "http://worker:9000?a=1",
            "",
        ] {
            let err = RemoteWorkerPool::with_ca(
                &[bad_url.to_string()],
                "t",
                1,
                Duration::from_secs(1),
                Some(&pki.ca_pem),
            )
            .unwrap_err();
            assert!(
                matches!(err, RemoteWorkerError::InvalidUrl { .. }),
                "expected InvalidUrl for `{bad_url}`, got {err:?}"
            );
        }

        let none = RemoteWorkerPool::new(&[], "t", 1, Duration::from_secs(1));
        assert_eq!(none.unwrap_err(), RemoteWorkerError::NoWorkers);
        let empty = RemoteWorkerPool::new(
            &["http://127.0.0.1:1".to_string()],
            "",
            1,
            Duration::from_secs(1),
        );
        assert_eq!(empty.unwrap_err(), RemoteWorkerError::EmptyToken);

        let missing_ca = pki.scratch.path().join("missing-ca.pem");
        let bad_ca = RemoteWorkerPool::with_ca(
            &["https://127.0.0.1:8444".to_string()],
            "t",
            1,
            Duration::from_secs(1),
            Some(&missing_ca),
        );
        assert!(matches!(bad_ca, Err(RemoteWorkerError::Tls(_))));

        let empty_ca = pki.scratch.path().join("empty.pem");
        std::fs::write(&empty_ca, b"not a pem cert").unwrap();
        let invalid_ca = RemoteWorkerPool::with_ca(
            &["https://127.0.0.1:8444".to_string()],
            "t",
            1,
            Duration::from_secs(1),
            Some(&empty_ca),
        );
        assert!(matches!(invalid_ca, Err(RemoteWorkerError::Tls(_))));
    }
}

#[cfg(test)]
mod http_tests {
    use super::super::{RemoteCompilerAdapter, WorkerState, routes};
    use super::fixture::{Probe, http_pool, remote_validate, snapshot};
    use crate::group_commit::is_validator_unavailable;
    use sace_engine::LanguageAdapter;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_worker_routes_validate_over_http_and_fail_closed_on_shutdown() {
        let probe = Arc::new(Probe::default());
        let worker_adapter: Arc<dyn LanguageAdapter> = probe.clone();
        let app = routes(WorkerState::new(worker_adapter, "s3cret", 7));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::tls::serve_http(listener, app, async move {
            stopped.await.ok();
        }));

        let local: Arc<dyn LanguageAdapter> = Arc::new(Probe::default());
        let good_pool = http_pool(&addr, "s3cret", 7);
        let remote = Arc::new(RemoteCompilerAdapter::new(
            Arc::clone(&local),
            Arc::clone(&good_pool),
        ));

        let p = Arc::clone(&good_pool);
        let health = tokio::task::spawn_blocking(move || p.health())
            .await
            .unwrap()
            .unwrap();
        assert!(health.ready);
        assert_eq!(health.generation, 7);
        assert_eq!(health.language, "test");

        assert_eq!(
            remote_validate(Arc::clone(&remote), snapshot("ok")).await,
            Ok(())
        );
        let diags = remote_validate(Arc::clone(&remote), snapshot("BAD"))
            .await
            .unwrap_err();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].symbol_id, "f");
        assert_eq!(diags[0].message, "syntax error");
        assert!(!is_validator_unavailable(&diags));
        assert_eq!(probe.validations.load(Ordering::SeqCst), 2);
        assert_eq!(remote.language(), "test");

        for bad_pool in [http_pool(&addr, "wrong", 7), http_pool(&addr, "s3cret", 6)] {
            let adapter = Arc::new(RemoteCompilerAdapter::new(Arc::clone(&local), bad_pool));
            let diags = remote_validate(adapter, snapshot("ok")).await.unwrap_err();
            assert!(is_validator_unavailable(&diags), "{diags:?}");
        }
        assert_eq!(probe.validations.load(Ordering::SeqCst), 2);

        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let diags = remote_validate(Arc::clone(&remote), snapshot("ok"))
            .await
            .unwrap_err();
        assert!(is_validator_unavailable(&diags), "{diags:?}");
        assert!(diags[0].message.contains("unavailable"), "{diags:?}");
    }
}

#[cfg(test)]
mod https_tests {
    use super::super::{RemoteCompilerAdapter, RemoteWorkerPool, WorkerState, routes};
    use super::fixture::{Probe, remote_validate, snapshot};
    use super::pki_fixture::generate_test_pki;
    use crate::group_commit::is_validator_unavailable;
    use sace_engine::LanguageAdapter;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_worker_https_succeeds_with_pinned_ca_and_rejects_untrusted_certs() {
        let pki = generate_test_pki(vec!["127.0.0.1".into(), "localhost".into()]);
        let server_tls = crate::tls::load_server_config(&crate::tls::TlsConfig {
            cert_pem: pki.cert_pem.clone(),
            key_pem: pki.key_pem.clone(),
            client_ca_pem: None,
            require_pq: true,
        })
        .unwrap();

        let probe = Arc::new(Probe::default());
        let worker_adapter: Arc<dyn LanguageAdapter> = probe.clone();
        let app = routes(WorkerState::new(worker_adapter, "tls-s3cret", 9));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("https://127.0.0.1:{port}");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::tls::serve_https(
            listener,
            server_tls,
            app,
            async move {
                stopped.await.ok();
            },
        ));

        let local: Arc<dyn LanguageAdapter> = Arc::new(Probe::default());
        let pinned_pool = Arc::new(
            RemoteWorkerPool::with_ca(
                std::slice::from_ref(&url),
                "tls-s3cret",
                9,
                Duration::from_secs(5),
                Some(&pki.ca_pem),
            )
            .unwrap(),
        );
        let remote = Arc::new(RemoteCompilerAdapter::new(
            Arc::clone(&local),
            Arc::clone(&pinned_pool),
        ));

        let p = Arc::clone(&pinned_pool);
        let health = tokio::task::spawn_blocking(move || p.health())
            .await
            .unwrap()
            .unwrap();
        assert!(health.ready);
        assert_eq!(health.generation, 9);
        assert_eq!(health.language, "test");

        assert_eq!(
            remote_validate(Arc::clone(&remote), snapshot("ok")).await,
            Ok(())
        );
        let diags = remote_validate(Arc::clone(&remote), snapshot("BAD"))
            .await
            .unwrap_err();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "syntax error");
        assert!(!is_validator_unavailable(&diags));
        assert_eq!(probe.validations.load(Ordering::SeqCst), 2);

        // Wrong CA and system roots must both fail closed on health and validate.
        for bad_ca in [Some(pki.other_ca_pem.as_path()), None] {
            let untrusted = Arc::new(
                RemoteWorkerPool::with_ca(
                    std::slice::from_ref(&url),
                    "tls-s3cret",
                    9,
                    Duration::from_secs(5),
                    bad_ca,
                )
                .unwrap(),
            );
            let p = Arc::clone(&untrusted);
            let err = tokio::task::spawn_blocking(move || p.health())
                .await
                .unwrap()
                .unwrap_err();
            assert!(err.contains("tls handshake"), "expected tls error: {err}");
            let adapter = Arc::new(RemoteCompilerAdapter::new(Arc::clone(&local), untrusted));
            let diags = remote_validate(adapter, snapshot("ok")).await.unwrap_err();
            assert!(is_validator_unavailable(&diags), "{diags:?}");
            assert!(diags[0].message.contains("tls handshake"), "{diags:?}");
        }
        assert_eq!(probe.validations.load(Ordering::SeqCst), 2);

        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod https_hostname_tests {
    use super::super::{RemoteCompilerAdapter, RemoteWorkerPool, WorkerState, routes};
    use super::fixture::{Probe, remote_validate, snapshot};
    use super::pki_fixture::generate_test_pki;
    use crate::group_commit::is_validator_unavailable;
    use sace_engine::LanguageAdapter;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_worker_https_rejects_hostname_mismatch() {
        let pki = generate_test_pki(vec!["worker.internal".into()]);
        let server_tls = crate::tls::load_server_config(&crate::tls::TlsConfig {
            cert_pem: pki.cert_pem.clone(),
            key_pem: pki.key_pem.clone(),
            client_ca_pem: None,
            require_pq: false,
        })
        .unwrap();

        let probe = Arc::new(Probe::default());
        let worker_adapter: Arc<dyn LanguageAdapter> = probe.clone();
        let app = routes(WorkerState::new(worker_adapter, "tls-s3cret", 3));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("https://127.0.0.1:{port}");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::tls::serve_https(
            listener,
            server_tls,
            app,
            async move {
                stopped.await.ok();
            },
        ));

        let pool = Arc::new(
            RemoteWorkerPool::with_ca(
                &[url],
                "tls-s3cret",
                3,
                Duration::from_secs(5),
                Some(&pki.ca_pem),
            )
            .unwrap(),
        );
        let p = Arc::clone(&pool);
        let err = tokio::task::spawn_blocking(move || p.health())
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.contains("tls handshake"), "expected tls error: {err}");

        let local: Arc<dyn LanguageAdapter> = Arc::new(Probe::default());
        let adapter = Arc::new(RemoteCompilerAdapter::new(local, pool));
        let diags = remote_validate(adapter, snapshot("ok")).await.unwrap_err();
        assert!(is_validator_unavailable(&diags), "{diags:?}");
        assert_eq!(probe.validations.load(Ordering::SeqCst), 0);

        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
