use super::parse::json_array_of_objects;
use super::{
    CommandRunner, ExistingPr, ForgeError, ForgeKind, ForgePort, ForgeRepo, OpenPrRequest,
    OpenedPr, forge_with_runner, parse_forge_host, parse_forge_remote,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

type Calls = Arc<Mutex<Vec<Vec<String>>>>;
type Reply = Result<String, ForgeError>;

/// Records every invocation and answers with queued replies (empty stdout once drained).
struct MockRunner {
    calls: Calls,
    replies: Mutex<VecDeque<Reply>>,
}

impl CommandRunner for MockRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
        let mut call = vec![program.to_owned()];
        call.extend(args.iter().cloned());
        self.calls.lock().unwrap().push(call);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(String::new()))
    }
}

fn mock_forge(
    remote: &str,
    kind: Option<ForgeKind>,
    replies: Vec<Reply>,
) -> (Box<dyn ForgePort>, Calls) {
    let calls = Calls::default();
    let runner = MockRunner {
        calls: Arc::clone(&calls),
        replies: Mutex::new(replies.into()),
    };
    let repo = parse_forge_remote(remote, kind, None).unwrap();
    (forge_with_runner(repo, Box::new(runner)), calls)
}

fn replies(texts: &[&str]) -> Vec<Reply> {
    texts.iter().map(|text| Ok(String::from(*text))).collect()
}

fn argv(call: &[&str]) -> Vec<String> {
    call.iter().map(|arg| String::from(*arg)).collect()
}

fn parsed(remote: &str, kind: Option<ForgeKind>) -> ForgeRepo {
    parse_forge_remote(remote, kind, None).unwrap()
}

fn request(title: &str, body: &str, draft: bool) -> OpenPrRequest {
    OpenPrRequest {
        base_branch: "main".into(),
        head_branch: "feature/x".into(),
        title: title.into(),
        body: body.into(),
        draft,
    }
}

#[test]
fn forge_kind_round_trips_its_config_spelling() {
    for kind in ForgeKind::ALL {
        assert_eq!(ForgeKind::parse(kind.as_str()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert_eq!(
        ForgeKind::parse("azure-devops"),
        Some(ForgeKind::AzureDevops)
    );
    assert_eq!(ForgeKind::parse("GitHub"), None);
}

#[test]
fn parses_github_remotes_in_every_url_form_and_strips_credentials() {
    let expected = ForgeRepo {
        kind: ForgeKind::Github,
        host: "github.com".into(),
        owner_path: "acme".into(),
        repo: "widgets".into(),
        base_url: "https://github.com/acme/widgets".into(),
    };
    for remote in [
        "https://github.com/acme/widgets.git",
        "https://github.com/acme/widgets/",
        "git@github.com:acme/widgets.git",
        "ssh://git@github.com/acme/widgets.git",
        "ssh://git@ssh.github.com:443/acme/widgets.git",
        "https://x-access-token:ghp_SECRET123@github.com/acme/widgets.git",
        "  HTTPS://GitHub.com/acme/widgets.git  ",
    ] {
        let repo = parsed(remote, None);
        assert_eq!(repo, expected, "{remote}");
        assert!(!format!("{repo:?}").contains("SECRET"), "{remote}");
    }
}

#[test]
fn github_enterprise_is_explicit_and_keeps_its_own_host_and_port() {
    let remote = "git@ghe.corp.internal:platform/api.git";
    assert_eq!(parsed(remote, None).kind, ForgeKind::None);
    let ghe = parsed(remote, Some(ForgeKind::Github));
    assert_eq!(
        (
            ghe.host.as_str(),
            ghe.owner_path.as_str(),
            ghe.repo.as_str()
        ),
        ("ghe.corp.internal", "platform", "api")
    );
    assert_eq!(ghe.base_url, "https://ghe.corp.internal/platform/api");
    let port = parsed(
        "https://ghe.corp.internal:8443/platform/api.git",
        Some(ForgeKind::Github),
    );
    assert_eq!(port.host, "ghe.corp.internal");
    assert_eq!(port.base_url, "https://ghe.corp.internal:8443/platform/api");
    let pinned = parse_forge_remote(
        "git@ssh-git.corp.internal:platform/api.git",
        Some(ForgeKind::Github),
        Some("GHE.corp.internal:8443"),
    )
    .unwrap();
    assert_eq!(pinned.host, "ghe.corp.internal");
    assert_eq!(
        pinned.base_url,
        "https://ghe.corp.internal:8443/platform/api"
    );
    assert_eq!(
        parsed("https://github.example.com/a/b", None).kind,
        ForgeKind::Github
    );
}

#[test]
fn gitlab_keeps_nested_subgroups_in_the_owner_path() {
    assert_eq!(
        parsed("git@gitlab.com:org/sub/repo.git", None),
        ForgeRepo {
            kind: ForgeKind::Gitlab,
            host: "gitlab.com".into(),
            owner_path: "org/sub".into(),
            repo: "repo".into(),
            base_url: "https://gitlab.com/org/sub/repo".into(),
        }
    );
    let hosted = parsed("https://gitlab.corp.internal/a/b/c/svc.git", None);
    assert_eq!(
        (hosted.kind, hosted.owner_path.as_str()),
        (ForgeKind::Gitlab, "a/b/c")
    );
    let explicit = parsed(
        "ssh://git@code.corp.internal:2222/team/svc.git",
        Some(ForgeKind::Gitlab),
    );
    assert_eq!(explicit.base_url, "https://code.corp.internal/team/svc");
    assert!(parse_forge_remote("https://gitlab.com/solo", None, None).is_err());
}

#[test]
fn bitbucket_cloud_and_server_remotes_map_to_their_web_urls() {
    let cloud = parsed("git@bitbucket.org:team/app.git", None);
    assert_eq!(
        (
            cloud.kind,
            cloud.owner_path.as_str(),
            cloud.base_url.as_str()
        ),
        (
            ForgeKind::Bitbucket,
            "team",
            "https://bitbucket.org/team/app"
        )
    );
    let server = parsed(
        "https://bb.corp.internal/scm/PROJ/app.git",
        Some(ForgeKind::Bitbucket),
    );
    assert_eq!(server.owner_path, "PROJ");
    assert_eq!(
        server.base_url,
        "https://bb.corp.internal/projects/PROJ/repos/app"
    );
    let ssh = parsed(
        "ssh://git@bb.corp.internal:7999/proj/app.git",
        Some(ForgeKind::Bitbucket),
    );
    assert_eq!(ssh.host, "bb.corp.internal");
    assert_eq!(
        ssh.base_url,
        "https://bb.corp.internal/projects/proj/repos/app"
    );
    let personal = parsed(
        "https://bb.corp.internal/context/scm/~alice/app.git",
        Some(ForgeKind::Bitbucket),
    );
    assert_eq!(
        personal.base_url,
        "https://bb.corp.internal/context/users/alice/repos/app"
    );
}

#[test]
fn azure_devops_https_and_ssh_v3_remotes_agree() {
    let expected = ForgeRepo {
        kind: ForgeKind::AzureDevops,
        host: "dev.azure.com".into(),
        owner_path: "acme/Platform".into(),
        repo: "api".into(),
        base_url: "https://dev.azure.com/acme/Platform/_git/api".into(),
    };
    for remote in [
        "https://acme@dev.azure.com/acme/Platform/_git/api",
        "https://dev.azure.com/acme/Platform/_git/api",
        "git@ssh.dev.azure.com:v3/acme/Platform/api",
    ] {
        assert_eq!(parsed(remote, None), expected, "{remote}");
    }
    let legacy = parsed("https://acme.visualstudio.com/Platform/_git/api", None);
    assert_eq!(
        (legacy.kind, legacy.base_url.as_str()),
        (
            ForgeKind::AzureDevops,
            "https://acme.visualstudio.com/Platform/_git/api"
        )
    );
    assert!(parse_forge_remote("https://dev.azure.com/acme/Platform/api", None, None).is_err());
}

#[test]
fn hostile_remotes_and_hosts_are_refused_without_echoing_credentials() {
    for remote in [
        "",
        "   ",
        "ext::sh -c id",
        "file:///tmp/repo.git",
        "https://-evil.example/a/b",
        "https://github.com/acme/../b",
        "https://github.com/acme/-b",
        "https://github.com/acme",
        "https://[::1]/a/b",
        "https://github.com:x/a/b",
        "github.com/acme/widgets",
    ] {
        assert!(parse_forge_remote(remote, None, None).is_err(), "{remote}");
    }
    let err = parse_forge_remote("https://user:hunter2@github.com/acme", None, None).unwrap_err();
    assert!(!err.contains("hunter2"), "{err}");
    for host in [
        "",
        "evil.example/path",
        "https://ghe.example",
        "-x",
        "a b",
        "user@ghe.example",
        "ghe.example:0",
        "ghe.example:99999",
    ] {
        assert!(parse_forge_host(host).is_err(), "{host}");
        let remote = "git@ghe.example:a/b.git";
        assert!(
            parse_forge_remote(remote, Some(ForgeKind::Github), Some(host)).is_err(),
            "{host}"
        );
    }
}

#[test]
fn compare_urls_cover_every_forge_and_encode_branch_names() {
    let cases = [
        (
            "https://github.com/acme/widgets.git",
            None,
            Some("https://github.com/acme/widgets/compare/main...feature/x%2By?expand=1"),
        ),
        (
            "git@ghe.corp.internal:platform/api.git",
            Some(ForgeKind::Github),
            Some("https://ghe.corp.internal/platform/api/compare/main...feature/x%2By?expand=1"),
        ),
        (
            "git@gitlab.com:org/sub/repo.git",
            None,
            Some(
                "https://gitlab.com/org/sub/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=feature%2Fx%2By&merge_request%5Btarget_branch%5D=main",
            ),
        ),
        (
            "git@bitbucket.org:team/app.git",
            None,
            Some(
                "https://bitbucket.org/team/app/pull-requests/new?source=feature%2Fx%2By&dest=main",
            ),
        ),
        (
            "https://bb.corp.internal/scm/PROJ/app.git",
            Some(ForgeKind::Bitbucket),
            Some(
                "https://bb.corp.internal/projects/PROJ/repos/app/pull-requests?create&sourceBranch=refs%2Fheads%2Ffeature%2Fx%2By&targetBranch=refs%2Fheads%2Fmain",
            ),
        ),
        (
            "git@ssh.dev.azure.com:v3/acme/Platform/api",
            None,
            Some(
                "https://dev.azure.com/acme/Platform/_git/api/pullrequestcreate?sourceRef=feature%2Fx%2By&targetRef=main",
            ),
        ),
        ("https://code.example.org/team/app.git", None, None),
    ];
    for (remote, kind, expected) in cases {
        let (forge, calls) = mock_forge(remote, kind, Vec::new());
        assert_eq!(
            forge.compare_url("main", "feature/x+y").as_deref(),
            expected,
            "{remote}"
        );
        let manual = forge.manual_instructions("main", "feature/x+y");
        assert!(
            manual.contains("`feature/x+y`") && manual.contains("`main`"),
            "{manual}"
        );
        if let Some(url) = expected {
            assert!(manual.contains(url), "{manual}");
        } else {
            assert_eq!(forge.kind(), ForgeKind::None);
            assert!(manual.contains("[bridges.git] forge"), "{manual}");
        }
        assert!(calls.lock().unwrap().is_empty());
    }
}

#[test]
fn github_and_enterprise_drive_gh_with_a_host_qualified_repo() {
    let list = "12\thttps://ghe.corp.internal/platform/api/pull/12\tdev\n\
                13\thttps://ghe.corp.internal/platform/api/pull/13\tmain\n";
    let created = "Creating pull request\nhttps://ghe.corp.internal/platform/api/pull/42\n";
    let (forge, calls) = mock_forge(
        "git@ghe.corp.internal:platform/api.git",
        Some(ForgeKind::Github),
        replies(&[list, "", created]),
    );
    assert_eq!(
        forge.find_pr("feature/x", "main").unwrap(),
        Some(ExistingPr {
            id: "13".into(),
            url: "https://ghe.corp.internal/platform/api/pull/13".into(),
            base_branch: "main".into(),
        })
    );
    assert_eq!(forge.find_pr("feature/x", "main").unwrap(), None);
    let opened = forge
        .open_pr(&request("Add x", "--body that looks like a flag", true))
        .unwrap();
    assert_eq!(
        opened,
        OpenedPr {
            id: "42".into(),
            url: "https://ghe.corp.internal/platform/api/pull/42".into(),
        }
    );
    forge.retarget_pr("42", "release/1").unwrap();
    forge.update_pr_body("42", "new body").unwrap();
    forge.close_pr("42", "superseded by #43").unwrap();
    forge.close_pr("42", "  ").unwrap();
    let repo = "ghe.corp.internal/platform/api";
    let find = argv(&[
        "gh",
        "pr",
        "list",
        "--repo",
        repo,
        "--state",
        "open",
        "--head",
        "feature/x",
        "--limit",
        "100",
        "--json",
        "number,url,baseRefName,isCrossRepository",
        "--jq",
        ".[] | select(.isCrossRepository == false) | [.number,.url,.baseRefName] | @tsv",
    ]);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            find.clone(),
            find,
            argv(&[
                "gh",
                "pr",
                "create",
                "--repo",
                repo,
                "--base",
                "main",
                "--head",
                "feature/x",
                "--title=Add x",
                "--body=--body that looks like a flag",
                "--draft",
            ]),
            argv(&[
                "gh",
                "pr",
                "edit",
                "42",
                "--repo",
                repo,
                "--base",
                "release/1"
            ]),
            argv(&["gh", "pr", "edit", "42", "--repo", repo, "--body=new body"]),
            argv(&[
                "gh",
                "pr",
                "close",
                "42",
                "--repo",
                repo,
                "--comment=superseded by #43",
            ]),
            argv(&["gh", "pr", "close", "42", "--repo", repo]),
        ]
    );

    let (dotcom, calls) = mock_forge("https://github.com/acme/widgets.git", None, Vec::new());
    assert_eq!(dotcom.find_pr("feature/x", "main").unwrap(), None);
    assert_eq!(calls.lock().unwrap()[0][4], "github.com/acme/widgets");
}

#[test]
fn gitlab_drives_glab_with_the_repository_url_and_reads_top_level_mr_fields() {
    let list = r#"[{"id":901,"iid":7,"source_project_id":5,"target_project_id":5,
        "author":{"id":3,"username":"bot","web_url":"https://gitlab.com/bot"},
        "title":"Fix \"quoted\" } ] { [","labels":["a","b"],"target_branch":"dev",
        "web_url":"https://gitlab.com/org/sub/repo/-/merge_requests/7"},
      {"iid":8,"source_project_id":6,"target_project_id":5,"target_branch":"main",
        "web_url":"https://gitlab.com/fork/repo/-/merge_requests/8"},
      {"iid":9,"source_project_id":5,"target_project_id":5,"target_branch":"main",
        "description":null,"draft":false}]"#;
    let objects = json_array_of_objects(list).unwrap();
    assert_eq!(
        objects[0].get("web_url").map(String::as_str),
        Some("https://gitlab.com/org/sub/repo/-/merge_requests/7")
    );
    assert_eq!(
        objects[0].get("title").map(String::as_str),
        Some("Fix \"quoted\" } ] { [")
    );
    assert!(!objects[0].contains_key("username"));
    assert_eq!(
        objects[2].get("description").map(String::as_str),
        Some("null")
    );
    for broken in ["[{\"iid\":1", "{}", "[1]", "[{}] trailing"] {
        assert_eq!(json_array_of_objects(broken), None, "{broken}");
    }

    let created = "Creating merge request for feature/x into main in org/sub/repo\n\n\
                   !10 Add x (feature/x)\n https://gitlab.com/org/sub/repo/-/merge_requests/10\n";
    let (forge, calls) = mock_forge(
        "git@gitlab.com:org/sub/repo.git",
        None,
        replies(&[list, "[]", created]),
    );
    assert_eq!(
        forge.find_pr("feature/x", "main").unwrap(),
        Some(ExistingPr {
            id: "9".into(),
            url: "https://gitlab.com/org/sub/repo/-/merge_requests/9".into(),
            base_branch: "main".into(),
        })
    );
    assert_eq!(forge.find_pr("feature/x", "main").unwrap(), None);
    let opened = forge.open_pr(&request("Add x", "Body", false)).unwrap();
    assert_eq!(opened.id, "10");
    assert_eq!(
        opened.url,
        "https://gitlab.com/org/sub/repo/-/merge_requests/10"
    );
    forge.retarget_pr("10", "release/1").unwrap();
    forge.update_pr_body("10", "-new body").unwrap();
    forge.close_pr("10", "superseded").unwrap();
    let repo = "https://gitlab.com/org/sub/repo";
    let find = argv(&[
        "glab",
        "mr",
        "list",
        "--repo",
        repo,
        "--source-branch",
        "feature/x",
        "--output",
        "json",
    ]);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            find.clone(),
            find,
            argv(&[
                "glab",
                "mr",
                "create",
                "--repo",
                repo,
                "--source-branch",
                "feature/x",
                "--target-branch",
                "main",
                "--title=Add x",
                "--description=Body",
                "--yes",
            ]),
            argv(&[
                "glab",
                "mr",
                "update",
                "10",
                "--repo",
                repo,
                "--target-branch",
                "release/1",
            ]),
            argv(&[
                "glab",
                "mr",
                "update",
                "10",
                "--repo",
                repo,
                "--description=-new body"
            ]),
            argv(&[
                "glab",
                "mr",
                "note",
                "create",
                "10",
                "--repo",
                repo,
                "--message=superseded",
            ]),
            argv(&["glab", "mr", "close", "10", "--repo", repo]),
        ]
    );
}

#[test]
fn forges_without_a_cli_return_manual_instructions_and_never_run_a_command() {
    for (remote, kind, needle) in [
        (
            "git@bitbucket.org:team/app.git",
            None,
            "https://bitbucket.org/team/app/pull-requests/new?source=feature%2Fx&dest=main",
        ),
        (
            "https://dev.azure.com/acme/Platform/_git/api",
            None,
            "https://dev.azure.com/acme/Platform/_git/api/pullrequestcreate?sourceRef=feature%2Fx&targetRef=main",
        ),
        (
            "https://code.example.org/team/app.git",
            Some(ForgeKind::None),
            "No forge is configured",
        ),
    ] {
        let (forge, calls) = mock_forge(remote, kind, Vec::new());
        match forge.open_pr(&request("T", "", false)) {
            Err(ForgeError::Unsupported {
                kind: reported,
                manual,
            }) => {
                assert_eq!(reported, forge.kind());
                assert!(manual.contains(needle), "{manual}");
            }
            other => panic!("{remote}: {other:?}"),
        }
        for result in [
            forge.find_pr("feature/x", "main").map(|_| ()),
            forge.retarget_pr("1", "main"),
            forge.update_pr_body("1", "b"),
            forge.close_pr("1", "r"),
        ] {
            assert!(
                matches!(result, Err(ForgeError::Unsupported { .. })),
                "{remote}: {result:?}"
            );
        }
        assert!(calls.lock().unwrap().is_empty(), "{remote}");
    }
}

#[test]
fn option_like_branches_and_non_numeric_ids_are_refused_before_any_command_runs() {
    let denied = ForgeError::Command {
        program: "gh".into(),
        message: "HTTP 401".into(),
    };
    let (forge, calls) = mock_forge(
        "https://github.com/acme/widgets",
        None,
        vec![Err(denied.clone()), Ok("not a url".into())],
    );
    let invalid = |result: Result<(), ForgeError>| matches!(result, Err(ForgeError::Invalid(_)));
    assert!(invalid(
        forge.find_pr("--upload-pack=x", "main").map(|_| ())
    ));
    assert!(invalid(forge.retarget_pr("12; rm -rf /", "main")));
    assert!(invalid(forge.retarget_pr("12", "-main")));
    assert!(invalid(forge.update_pr_body("", "b")));
    assert!(invalid(forge.open_pr(&request(" ", "", false)).map(|_| ())));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(forge.close_pr("12", ""), Err(denied));
    assert!(matches!(
        forge.open_pr(&request("T", "", false)),
        Err(ForgeError::Parse { .. })
    ));
}
