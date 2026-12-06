#[cfg(test)]
mod core_tests {
    use super::super::{Args, cmd_repo, open_serve_registry, serve_config};
    use crate::registry::RepoRegistry;
    use sace_engine::ObjectStore;
    use sace_model::{Container, Contract, Snapshot, SymbolVersion};
    use std::collections::BTreeSet;

    const SCHEMA: &str = "CREATE TABLE users (\n  id INT PRIMARY KEY\n);\n\nCREATE TABLE orders (\n  id INT PRIMARY KEY,\n  user_id INT REFERENCES users(id)\n);\n";

    /// `db/schema.sql` tracked as ONE opaque `text` document (the Day 0 shape).
    fn day0_snapshot() -> Snapshot {
        let (cid, sid) = ("ctr_text_db_schema_sql", "sym_text_db_schema_sql__document");
        let mut ctr = Container::new(cid, "text", "file", "db/schema.sql", true);
        ctr.members.push(sid.to_string());
        ctr.rehash();
        let mut sv = SymbolVersion {
            symbol_id: sid.into(),
            alive: true,
            language: "text".into(),
            kind: "document".into(),
            display_name: "db/schema.sql".into(),
            namespace: "db/schema.sql".into(),
            container_id: cid.into(),
            parent_id: None,
            visibility: "public".into(),
            body: SCHEMA.into(),
            doc: String::new(),
            contract: Contract::new("text", ""),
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
        let mut snap = Snapshot::default();
        snap.containers.insert(cid.into(), ctr);
        snap.symbols.insert(sid.into(), sv);
        snap.compute_id();
        snap
    }

    fn passthrough_spec() -> (String, Vec<String>) {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/passthrough_adapter.py");
        let python = sace_host::resolve_python(None)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        ("text".into(), vec![python, script.display().to_string()])
    }

    fn repo_cli(raw: &[&str]) -> Result<(), super::super::CliError> {
        let raw: Vec<String> = raw.iter().map(ToString::to_string).collect();
        cmd_repo(&raw)
    }

    #[test]
    fn repo_add_adapter_cli_validates_then_promotes_and_persists() {
        let dir = std::env::temp_dir().join(format!("sace-cli-add-adapter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.display().to_string();
        {
            let reg = RepoRegistry::open_at(&dir).unwrap();
            reg.import_snapshot(
                reg.new_entry("live", None, vec![passthrough_spec()])
                    .unwrap(),
                "seed",
                day0_snapshot(),
            )
            .unwrap();
        }
        let base = || {
            let reg = RepoRegistry::open_at(&dir).unwrap();
            let entry = reg.get_entry("live").unwrap();
            let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 4).unwrap();
            (entry.adapters, store.get_ref("main").unwrap())
        };
        let before = base();
        for bad in [
            vec!["add-adapter", "--data-dir", &data, "--id", "live"],
            vec![
                "add-adapter",
                "--data-dir",
                &data,
                "--id",
                "live",
                "--adapter",
                "sql",
            ],
            vec![
                "add-adapter",
                "--data-dir",
                &data,
                "--id",
                "live",
                "--adapter",
                "lua=builtin",
            ],
            vec![
                "add-adapter",
                "--data-dir",
                &data,
                "--id",
                "nope",
                "--adapter",
                "sql=builtin",
            ],
            vec![
                "add-adapter",
                "--data-dir",
                &data,
                "--id",
                "live",
                "--adapter",
                "text=builtin-x",
            ],
            vec![
                "add-adapter",
                "--data-dir",
                &data,
                "--id",
                "live",
                "--adapter",
                "sql=builtin",
                "--promote",
                "--no-promote",
            ],
            vec![
                "add-adapter",
                "--data-dir",
                &data,
                "--id",
                "live",
                "--adapter",
                "sql=builtin",
                "--import",
            ],
            vec!["register", "--data-dir", &data, "--id", "x", "--no-promote"],
            vec![
                "register",
                "--data-dir",
                &data,
                "--id",
                "x",
                "--adapter",
                "sql=builtin",
                "--adapter",
                "sql=builtin",
            ],
        ] {
            assert!(repo_cli(&bad).is_err(), "{bad:?} must be refused");
        }
        assert_eq!(base(), before, "refusals mutate nothing");

        repo_cli(&[
            "add-adapter",
            "--data-dir",
            &data,
            "--id",
            "live",
            "--adapter",
            "sql=builtin",
            "--agent",
            "cli-ops",
        ])
        .unwrap();
        let (adapters, head) = base();
        assert_ne!(head, before.1, "one promotion commit landed");
        assert_eq!(adapters.len(), 2);
        assert_eq!(
            adapters[1],
            ("sql".to_string(), vec!["builtin".to_string()])
        );
        let reg = RepoRegistry::open_at(&dir).unwrap();
        let entry = reg.get_entry("live").unwrap();
        let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 4).unwrap();
        let commit = store.get_commit(&head).unwrap();
        assert_eq!(commit.agent_id, "cli-ops");
        let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
        assert!(
            snap.containers
                .values()
                .any(|c| c.path_meta == "db/schema.sql" && c.language == "sql")
        );
        // `--no-promote` registers without touching `main`.
        repo_cli(&[
            "add-adapter",
            "--data-dir",
            &data,
            "--id",
            "live",
            "--adapter",
            "css=builtin",
            "--no-promote",
        ])
        .unwrap();
        assert_eq!(base().1, head);
        assert_eq!(base().0.len(), 3);
        drop((store, reg));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn repo_register_pins_by_default_and_repo_pin_promotes_a_rebuilt_adapter() {
        let dir = std::env::temp_dir().join(format!("sace-cli-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let script = checkout.join("passthrough_adapter.py");
        let (_, fixture) = passthrough_spec();
        std::fs::copy(&fixture[1], &script).unwrap();
        let data = dir.join("data").display().to_string();
        let python = &fixture[0];
        let spec = format!("text={python},{}", script.display());
        let other = format!("notes={python},{}", script.display());

        repo_cli(&[
            "register",
            "--data-dir",
            &data,
            "--id",
            "pinned",
            "--adapter",
            &spec,
        ])
        .unwrap();
        repo_cli(&[
            "register",
            "--data-dir",
            &data,
            "--id",
            "raw",
            "--adapter",
            &other,
            "--no-pin",
        ])
        .unwrap();
        let reg = RepoRegistry::open_at(dir.join("data")).unwrap();
        let pinned = reg.get_entry("pinned").unwrap();
        let hash = pinned.pins["text"].hash.clone();
        assert_ne!(pinned.adapters[0].1[1], script.display().to_string());
        let raw = reg.get_entry("raw").unwrap();
        assert!(raw.pins.is_empty());
        assert_eq!(raw.adapters[0].1[1], script.display().to_string());
        drop(reg);

        repo_cli(&["show", "--data-dir", &data, "--id", "pinned"]).unwrap();
        for bad in [
            vec!["show", "--data-dir", &data, "--id", "nope"],
            vec!["pin", "--data-dir", &data, "--id", "pinned", "--no-pin"],
            vec!["list", "--data-dir", &data, "--language", "text"],
            vec![
                "pin",
                "--data-dir",
                &data,
                "--id",
                "pinned",
                "--language",
                "go",
            ],
        ] {
            assert!(repo_cli(&bad).is_err(), "{bad:?} must be refused");
        }

        std::fs::write(
            &script,
            std::fs::read_to_string(&fixture[1]).unwrap() + "\n# rebuilt\n",
        )
        .unwrap();
        let unchanged = RepoRegistry::open_at(dir.join("data")).unwrap();
        assert_eq!(
            unchanged.get_entry("pinned").unwrap().pins["text"].hash,
            hash
        );
        drop(unchanged);
        repo_cli(&[
            "pin",
            "--data-dir",
            &data,
            "--id",
            "pinned",
            "--language",
            "text",
        ])
        .unwrap();
        repo_cli(&["pin", "--data-dir", &data, "--id", "raw"]).unwrap();
        let reg = RepoRegistry::open_at(dir.join("data")).unwrap();
        assert_ne!(reg.get_entry("pinned").unwrap().pins["text"].hash, hash);
        assert!(reg.get_entry("raw").unwrap().pins.contains_key("notes"));
        drop(reg);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use crate::{
        ServerConfig, compiler_workers_for_cores, default_compiler_workers, default_test_slots,
        test_slots_for_cores,
    };

    fn serve_args(raw: &[&str]) -> Args {
        let raw: Vec<String> = raw.iter().map(ToString::to_string).collect();
        Args::parse(
            &raw,
            &["insecure-http"],
            &["lease-ms", "workers", "test-slots"],
        )
        .unwrap()
    }

    #[test]
    fn compiler_workers_scale_with_cores_within_bounds() {
        for (cores, workers) in [
            (0, 4),
            (1, 4),
            (2, 4),
            (8, 4),
            (9, 4),
            (10, 5),
            (16, 8),
            (24, 12),
            (32, 16),
            (64, 16),
            (512, 16),
        ] {
            assert_eq!(compiler_workers_for_cores(cores), workers, "{cores} cores");
        }
        let host = default_compiler_workers();
        assert!((4..=16).contains(&host), "{host}");
        assert_eq!(ServerConfig::default().compiler_workers_per_repo, host);
    }

    #[test]
    fn workers_flag_overrides_the_host_default_verbatim() {
        let auto = serve_config(&serve_args(&["--insecure-http"])).unwrap();
        assert_eq!(auto.compiler_workers_per_repo, default_compiler_workers());
        for n in ["1", "3", "64"] {
            let config = serve_config(&serve_args(&["--workers", n])).unwrap();
            assert_eq!(config.compiler_workers_per_repo.to_string(), n);
        }
        let inline = serve_config(&serve_args(&["--workers=7"])).unwrap();
        assert_eq!(inline.compiler_workers_per_repo, 7);
        assert!(serve_config(&serve_args(&["--workers", "0"])).is_err());
        assert!(serve_config(&serve_args(&["--workers", "many"])).is_err());
    }

    #[test]
    fn test_slots_scale_with_cores_within_bounds() {
        for (cores, slots) in [
            (0, 2),
            (1, 2),
            (4, 2),
            (8, 2),
            (11, 2),
            (12, 3),
            (16, 4),
            (64, 4),
        ] {
            assert_eq!(test_slots_for_cores(cores), slots, "{cores} cores");
        }
        let host = default_test_slots();
        assert!((2..=4).contains(&host), "{host}");
        assert_eq!(ServerConfig::default().test_slots_per_repo, host);
    }

    #[test]
    fn test_slots_flag_overrides_the_host_default_and_reaches_the_registry() {
        let auto = serve_config(&serve_args(&["--insecure-http"])).unwrap();
        assert_eq!(auto.test_slots_per_repo, default_test_slots());
        for n in ["1", "3", "16"] {
            let config = serve_config(&serve_args(&["--test-slots", n])).unwrap();
            assert_eq!(config.test_slots_per_repo.to_string(), n);
        }
        let inline = serve_config(&serve_args(&["--test-slots=5"])).unwrap();
        assert_eq!(inline.test_slots_per_repo, 5);
        assert!(serve_config(&serve_args(&["--test-slots", "0"])).is_err());
        assert!(serve_config(&serve_args(&["--test-slots", "-1"])).is_err());
        assert!(serve_config(&serve_args(&["--test-slots", "many"])).is_err());

        let dir = std::env::temp_dir().join(format!("sace-test-slots-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = serve_config(&serve_args(&["--test-slots", "3"])).unwrap();
        config.data_dir.clone_from(&dir);
        let registry = open_serve_registry(&config).unwrap();
        assert_eq!(registry.config().test_slots_per_repo, 3);
        drop(registry);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_from_args_handles_require_pq_and_rejects_insecure_http_conflict() {
        let parse = |raw: &[&str]| {
            let raw: Vec<String> = raw.iter().map(ToString::to_string).collect();
            Args::parse(
                &raw,
                &["insecure-http", "require-pq"],
                &["cert", "key", "client-ca"],
            )
            .unwrap()
        };

        let plain = super::super::tls_from_args(&parse(&["--insecure-http"])).unwrap();
        assert!(plain.is_none());

        let conflict = super::super::tls_from_args(&parse(&["--insecure-http", "--require-pq"]));
        assert!(
            conflict.is_err(),
            "--insecure-http must conflict with --require-pq"
        );

        let default_tls =
            super::super::tls_from_args(&parse(&["--cert", "a.pem", "--key", "a.key"]))
                .unwrap()
                .unwrap();
        assert!(!default_tls.require_pq);

        let pq_tls = super::super::tls_from_args(&parse(&[
            "--cert",
            "a.pem",
            "--key",
            "a.key",
            "--require-pq",
        ]))
        .unwrap()
        .unwrap();
        assert!(pq_tls.require_pq);
    }
}

#[cfg(test)]
mod git_cli_tests {
    use super::super::{Args, GIT_PULL_OPTS, GIT_STATUS_OPTS, git_pull_args, git_status_args};

    fn parse(raw: &[&str], flags: &[&str], opts: &[&str]) -> Args {
        let raw: Vec<String> = raw.iter().map(ToString::to_string).collect();
        Args::parse(&raw, flags, opts).unwrap()
    }

    #[test]
    fn git_status_args_apply_defaults_and_accept_inline_values() {
        let args = parse(
            &[
                "--url=https://h:8443",
                "--repo",
                "sace",
                "--token=t0k",
                "--ca",
                "/ca.pem",
            ],
            &[],
            GIT_STATUS_OPTS,
        );
        let (cfg, request) = git_status_args(&args).unwrap();
        assert_eq!(cfg.endpoint_url, "https://h:8443");
        assert_eq!(cfg.bearer_token, "t0k");
        assert_eq!(cfg.ca_pem.as_deref(), Some(std::path::Path::new("/ca.pem")));
        assert_eq!(cfg.max_retries, 3);
        assert_eq!(request.repo, "sace");
        assert_eq!(request.target_ref, "main");
        assert_eq!(
            request.tracking_ref, None,
            "left to the server ([bridges.git])"
        );

        let args = parse(
            &[
                "--url",
                "http://h",
                "--repo=r",
                "--token",
                "t",
                "--target-ref=dev",
                "--tracking-ref",
                "up-dev",
            ],
            &[],
            GIT_STATUS_OPTS,
        );
        let (_, request) = git_status_args(&args).unwrap();
        assert_eq!(
            (request.target_ref.as_str(), request.tracking_ref.as_deref()),
            ("dev", Some("up-dev"))
        );
    }

    #[test]
    fn git_pull_args_carry_every_option_and_no_fetch() {
        let base = ["--url", "http://h:1", "--repo", "r", "--token", "t"];
        let (cfg, request) = git_pull_args(&parse(&base, &["no-fetch"], GIT_PULL_OPTS)).unwrap();
        assert_eq!(cfg.max_retries, 0, "a pull is never retried unless asked");
        // Omitted names are left to the server ([bridges.git], else its built-in defaults).
        assert_eq!(request.remote, None);
        assert_eq!(request.branch, None);
        assert_eq!(request.tracking_ref, None);
        assert_eq!(request.target_ref, "main");
        assert_eq!(request.from, None);
        assert!(request.fetch);

        let mut raw = base.to_vec();
        raw.extend([
            "--no-fetch",
            "--from=abc123",
            "--remote",
            "upstream",
            "--branch=trunk",
            "--tracking-ref",
            "upstream-trunk",
            "--target-ref=dev",
            "--max-retries",
            "2",
        ]);
        let (cfg, request) = git_pull_args(&parse(&raw, &["no-fetch"], GIT_PULL_OPTS)).unwrap();
        assert_eq!(cfg.max_retries, 2);
        assert_eq!(request.from.as_deref(), Some("abc123"));
        assert_eq!(request.remote.as_deref(), Some("upstream"));
        assert_eq!(request.branch.as_deref(), Some("trunk"));
        assert_eq!(request.tracking_ref.as_deref(), Some("upstream-trunk"));
        assert_eq!(request.target_ref, "dev");
        assert!(!request.fetch);
    }

    #[test]
    fn git_args_fail_closed() {
        let status_err = |raw: &[&str]| {
            git_status_args(&parse(raw, &[], GIT_STATUS_OPTS))
                .unwrap_err()
                .to_string()
        };
        let pull_err = |raw: &[&str]| {
            git_pull_args(&parse(raw, &["no-fetch"], GIT_PULL_OPTS))
                .unwrap_err()
                .to_string()
        };
        assert!(status_err(&["--repo", "r", "--token", "t"]).contains("--url"));
        assert!(status_err(&["--url", "http://h", "--token", "t"]).contains("--repo"));
        assert!(status_err(&["--url", "ftp://h", "--repo", "r", "--token", "t"]).contains("http"));
        assert!(status_err(&["--url", "http://h", "--repo=", "--token", "t"]).contains("--repo"));
        assert!(
            status_err(&[
                "--url",
                "http://h",
                "--repo",
                "r",
                "--token",
                "t",
                "--target-ref="
            ])
            .contains("--target-ref")
        );
        assert!(
            status_err(&["--url", "http://h", "--repo", "r", "--token", "t", "extra"])
                .contains("extra")
        );
        assert!(
            status_err(&[
                "--url",
                "http://h",
                "--repo",
                "r",
                "--token",
                "t",
                "--max-retries",
                "x"
            ])
            .contains("--max-retries")
        );
        assert!(
            pull_err(&[
                "--url", "http://h", "--repo", "r", "--token", "t", "--from="
            ])
            .contains("--from")
        );
        assert!(
            pull_err(&[
                "--url", "http://h", "--repo", "r", "--token", "t", "--branch", " "
            ])
            .contains("--branch")
        );

        let raw = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(Args::parse(&raw(&["--bogus", "x"]), &["no-fetch"], GIT_PULL_OPTS).is_err());
        assert!(Args::parse(&raw(&["--no-fetch=1"]), &["no-fetch"], GIT_PULL_OPTS).is_err());
        assert!(Args::parse(&raw(&["--no-fetch"]), &[], GIT_STATUS_OPTS).is_err());
        assert!(Args::parse(&raw(&["--url"]), &[], GIT_STATUS_OPTS).is_err());
    }
}

#[cfg(test)]
mod blob_store_cli_tests {
    use super::super::{
        Args, BLOB_STORE_OPTS, blob_store_config, blob_store_not_ready, describe_blob_store,
    };
    use crate::blob_store::{BlobError, BlobStoreConfig, S3Config};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    const SECRET: &str = "sup3r-s3cr3t-value";

    fn resolve(raw: &[&str], env: &[(&str, &str)]) -> Result<BlobStoreConfig, String> {
        let raw: Vec<String> = raw.iter().map(ToString::to_string).collect();
        let args = Args::parse(&raw, &["s3-create-bucket"], BLOB_STORE_OPTS).unwrap();
        let env: BTreeMap<String, String> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        blob_store_config(&args, Path::new("/data"), &|var| env.get(var).cloned())
            .map_err(|e| e.to_string())
    }

    fn s3(raw: &[&str], env: &[(&str, &str)]) -> S3Config {
        match resolve(raw, env).unwrap() {
            BlobStoreConfig::S3(cfg) => Some(cfg),
            BlobStoreConfig::Local { .. } => None,
        }
        .unwrap()
    }

    fn local(raw: &[&str], env: &[(&str, &str)]) -> PathBuf {
        match resolve(raw, env).unwrap() {
            BlobStoreConfig::Local { root } => Some(root),
            BlobStoreConfig::S3(_) => None,
        }
        .unwrap()
    }

    const S3_FLAGS: &[&str] = &[
        "--blob-store",
        "s3",
        "--s3-endpoint",
        "http://127.0.0.1:9100",
        "--s3-access-key",
        "rustfsadmin",
        "--s3-secret-key",
        SECRET,
    ];

    #[test]
    fn defaults_to_local_disk_under_the_data_dir() {
        assert_eq!(
            resolve(&[], &[]).unwrap(),
            BlobStoreConfig::Local {
                root: PathBuf::from("/data/blobs")
            }
        );
        assert_eq!(
            resolve(&[], &[("SACE_BLOB_STORE", "  ")]).unwrap(),
            BlobStoreConfig::default_local(Path::new("/data"))
        );
    }

    #[test]
    fn blob_dir_flag_wins_over_env_which_wins_over_default() {
        assert_eq!(
            local(&[], &[("SACE_BLOB_DIR", "/env/blobs")]),
            PathBuf::from("/env/blobs")
        );
        assert_eq!(
            local(
                &["--blob-dir", "/flag/blobs"],
                &[("SACE_BLOB_DIR", "/env/blobs")]
            ),
            PathBuf::from("/flag/blobs")
        );
        assert_eq!(
            local(&["--blob-store=LOCAL"], &[("SACE_BLOB_STORE", "s3")]),
            PathBuf::from("/data/blobs")
        );
    }

    #[test]
    fn s3_flags_fill_the_config_with_documented_defaults() {
        let cfg = s3(S3_FLAGS, &[]);
        assert_eq!(cfg.endpoint, "http://127.0.0.1:9100");
        assert_eq!(cfg.access_key, "rustfsadmin");
        assert_eq!(cfg.secret_key, SECRET);
        assert_eq!(cfg.bucket, "sace-blobs");
        assert_eq!(cfg.region, "us-east-1");
        assert_eq!(cfg.prefix, "");
        assert_eq!(cfg.public_endpoint, None);
        assert!(!cfg.create_bucket);

        let mut raw = S3_FLAGS.to_vec();
        raw.extend([
            "--s3-bucket",
            "assets",
            "--s3-region",
            "eu-west-1",
            "--s3-prefix",
            "team-a",
            "--s3-public-endpoint",
            "https://cdn.example.test",
            "--s3-create-bucket",
        ]);
        let cfg = s3(&raw, &[]);
        assert_eq!(cfg.bucket, "assets");
        assert_eq!(cfg.region, "eu-west-1");
        assert_eq!(cfg.prefix, "team-a");
        assert_eq!(
            cfg.public_endpoint.as_deref(),
            Some("https://cdn.example.test")
        );
        assert!(cfg.create_bucket);
    }

    #[test]
    fn s3_env_vars_back_every_flag_and_flags_win() {
        let env = [
            ("SACE_BLOB_STORE", "S3"),
            ("SACE_S3_ENDPOINT", "http://env:9000"),
            ("SACE_S3_PUBLIC_ENDPOINT", "http://public:9000"),
            ("SACE_S3_BUCKET", "env-bucket"),
            ("SACE_S3_REGION", "ap-south-1"),
            ("SACE_S3_ACCESS_KEY", "env-access"),
            ("SACE_S3_SECRET_KEY", "env-secret\n"),
            ("SACE_S3_PREFIX", "env-prefix"),
            ("SACE_S3_CREATE_BUCKET", "1"),
        ];
        let cfg = s3(&[], &env);
        assert_eq!(cfg.endpoint, "http://env:9000");
        assert_eq!(cfg.public_endpoint.as_deref(), Some("http://public:9000"));
        assert_eq!(cfg.bucket, "env-bucket");
        assert_eq!(cfg.region, "ap-south-1");
        assert_eq!(cfg.access_key, "env-access");
        assert_eq!(cfg.secret_key, "env-secret");
        assert_eq!(cfg.prefix, "env-prefix");
        assert!(cfg.create_bucket);

        let cfg = s3(S3_FLAGS, &env);
        assert_eq!(cfg.endpoint, "http://127.0.0.1:9100");
        assert_eq!(cfg.access_key, "rustfsadmin");
        assert_eq!(cfg.secret_key, SECRET);
        assert_eq!(cfg.bucket, "env-bucket");

        for (raw, want) in [
            ("true", true),
            ("TRUE", true),
            ("0", false),
            ("false", false),
        ] {
            let cfg = s3(S3_FLAGS, &[("SACE_S3_CREATE_BUCKET", raw)]);
            assert_eq!(cfg.create_bucket, want, "{raw}");
        }
        let bad = resolve(S3_FLAGS, &[("SACE_S3_CREATE_BUCKET", "maybe")]).unwrap_err();
        assert!(bad.contains("SACE_S3_CREATE_BUCKET"), "{bad}");
    }

    #[test]
    fn s3_without_endpoint_or_credentials_is_refused_by_name() {
        let none = resolve(&["--blob-store", "s3"], &[]).unwrap_err();
        for flag in ["--s3-endpoint", "--s3-access-key", "--s3-secret-key"] {
            assert!(none.contains(flag), "{none}");
        }
        let no_secret = resolve(
            &[
                "--blob-store",
                "s3",
                "--s3-endpoint",
                "http://127.0.0.1:9100",
                "--s3-access-key",
                "rustfsadmin",
            ],
            &[],
        )
        .unwrap_err();
        assert!(no_secret.contains("--s3-secret-key"), "{no_secret}");
        assert!(!no_secret.contains("--s3-endpoint"), "{no_secret}");
        assert!(!no_secret.contains("--s3-access-key"), "{no_secret}");
        let no_endpoint = resolve(
            &[
                "--blob-store",
                "s3",
                "--s3-access-key",
                "rustfsadmin",
                "--s3-secret-key",
                SECRET,
            ],
            &[],
        )
        .unwrap_err();
        assert!(no_endpoint.contains("--s3-endpoint"), "{no_endpoint}");
        assert!(!no_endpoint.contains(SECRET), "{no_endpoint}");
    }

    #[test]
    fn unknown_backend_is_refused() {
        let e = resolve(&["--blob-store", "gcs"], &[]).unwrap_err();
        assert!(e.contains("`local` or `s3`"), "{e}");
        assert!(resolve(&[], &[("SACE_BLOB_STORE", "ftp")]).is_err());
    }

    #[test]
    fn startup_log_and_errors_never_leak_the_secret_key() {
        let mut raw = S3_FLAGS.to_vec();
        raw.extend(["--s3-prefix", "team-a", "--s3-create-bucket"]);
        let cfg = resolve(&raw, &[]).unwrap();
        let line = describe_blob_store(&cfg);
        assert_eq!(
            line,
            "s3 (endpoint http://127.0.0.1:9100, bucket sace-blobs, region us-east-1, prefix team-a, create-bucket)"
        );
        let error = blob_store_not_ready(
            &cfg,
            &BlobError::S3 {
                status: 403,
                message: "InvalidAccessKeyId".into(),
            },
        )
        .to_string();
        assert!(error.contains("--s3-create-bucket"), "{error}");
        assert!(error.contains("HTTP 403"), "{error}");
        for text in [line, error, format!("{cfg:?}")] {
            assert!(!text.contains(SECRET), "secret leaked: {text}");
        }
        let local = BlobStoreConfig::default_local(Path::new("/data"));
        let expected_dir = Path::new("/data").join("blobs");
        assert_eq!(
            describe_blob_store(&local),
            format!("local (dir {})", expected_dir.display())
        );
        assert!(
            blob_store_not_ready(&local, &BlobError::Io("denied".into()))
                .to_string()
                .contains("--blob-dir")
        );
    }
}

#[cfg(test)]
mod remote_worker_and_group_commit_cli_tests {
    use super::super::{Args, USAGE, cmd_serve, serve_config};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};

    fn parse_serve(raw: &[&str]) -> Args {
        let raw: Vec<String> = raw.iter().map(ToString::to_string).collect();
        Args::parse(
            &raw,
            &["insecure-http", "require-pq", "worker-mode"],
            &[
                "group-commit-window-ms",
                "group-commit-max-batch",
                "remote-workers",
                "remote-worker-timeout-ms",
                "worker-token",
                "worker-ca",
                "worker-generation",
            ],
        )
        .unwrap()
    }

    #[test]
    fn group_commit_flags_are_hidden_from_usage_and_rejected() {
        assert!(!USAGE.contains("--group-commit-window-ms"));
        assert!(!USAGE.contains("--group-commit-max-batch"));
        assert!(USAGE.contains("--worker-ca"));
        assert!(USAGE.contains("http(s)://"));

        for (raw, flag) in [
            (
                &["--group-commit-window-ms", "10"][..],
                "--group-commit-window-ms",
            ),
            (
                &["--group-commit-window-ms=0"][..],
                "--group-commit-window-ms",
            ),
            (
                &["--group-commit-max-batch", "16"][..],
                "--group-commit-max-batch",
            ),
            (
                &["--group-commit-max-batch=1"][..],
                "--group-commit-max-batch",
            ),
        ] {
            let err = serve_config(&parse_serve(raw)).unwrap_err().to_string();
            assert!(err.contains(flag), "{err}");
            assert!(
                err.contains("not yet supported") && err.contains("group commit live wiring"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn cmd_serve_rejects_unwired_group_commit_flags() {
        for (raw, flag) in [
            (
                &["--insecure-http", "--group-commit-window-ms", "5"][..],
                "--group-commit-window-ms",
            ),
            (
                &[
                    "--worker-mode",
                    "--insecure-http",
                    "--group-commit-max-batch=8",
                ][..],
                "--group-commit-max-batch",
            ),
        ] {
            let args: Vec<String> = raw.iter().map(ToString::to_string).collect();
            let err = cmd_serve(&args).await.unwrap_err().to_string();
            assert!(err.contains(flag), "{err}");
            assert!(err.contains("not yet supported"), "{err}");
        }
    }

    #[test]
    fn remote_workers_cli_accepts_https_with_worker_ca_and_validates_flags() {
        let ca_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let scratch = sace_host::ScratchDir::new("sace-cli-worker-ca").unwrap();
        let ca_pem = scratch.path().join("worker-ca.pem");
        std::fs::write(&ca_pem, ca_cert.pem()).unwrap();
        let ca_str = ca_pem.display().to_string();

        let https_cfg = serve_config(&parse_serve(&[
            "--remote-workers",
            "https://worker.internal:8444,http://127.0.0.1:8445",
            "--worker-token",
            "s3cret",
            "--worker-ca",
            &ca_str,
            "--worker-generation",
            "4",
        ]))
        .unwrap();
        let pool = https_cfg.remote_workers.unwrap();
        assert_eq!(
            pool.endpoints(),
            &["https://worker.internal:8444", "http://127.0.0.1:8445"]
        );
        assert_eq!(pool.generation(), 4);

        let no_workers = serve_config(&parse_serve(&["--worker-ca", &ca_str]))
            .unwrap_err()
            .to_string();
        assert!(no_workers.contains("--worker-ca requires --remote-workers"));

        let empty_ca = serve_config(&parse_serve(&[
            "--remote-workers",
            "https://worker.internal:8444",
            "--worker-token",
            "s3cret",
            "--worker-ca=",
        ]))
        .unwrap_err()
        .to_string();
        assert!(empty_ca.contains("--worker-ca"));

        let missing = scratch.path().join("missing.pem").display().to_string();
        let bad_ca = serve_config(&parse_serve(&[
            "--remote-workers",
            "https://worker.internal:8444",
            "--worker-token",
            "s3cret",
            "--worker-ca",
            &missing,
        ]))
        .unwrap_err()
        .to_string();
        assert!(bad_ca.contains("tls"), "{bad_ca}");
    }
}
