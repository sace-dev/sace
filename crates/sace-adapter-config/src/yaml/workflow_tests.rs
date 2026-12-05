use super::{Job, RunStep, check, workflows};

fn jobs(text: &str) -> Vec<Job> {
    let mut wfs = workflows(text);
    assert_eq!(wfs.len(), 1, "{text}");
    assert_eq!(wfs[0].namespace, "jobs");
    wfs.remove(0).jobs
}

fn needs(job: &Job) -> Vec<&str> {
    job.needs.iter().map(|(n, _)| n.as_str()).collect()
}

fn run(script: &str, dir: &str) -> RunStep {
    RunStep {
        script: script.into(),
        dir: dir.into(),
    }
}

#[test]
fn needs_in_every_yaml_form_and_run_steps_are_extracted() {
    let text = concat!(
        "on: push\n",
        "defaults:\n  run:\n    working-directory: web\n",
        "jobs:\n",
        "  build:\n    runs-on: x\n    steps:\n",
        "      - uses: actions/checkout@v4\n",
        "      - name: Build\n        run: npm run build # comment\n",
        "      - run: |\n          cd sub\n          npm test\n        working-directory: ./api\n",
        "      - run: >-\n          npm run\n          lint\n",
        "      -\n        run: \"yarn e2e\"\n",
        "      - with:\n          run: not-a-step\n",
        "  lint:\n    needs: build\n    defaults:\n      run:\n        working-directory: tools\n    steps:\n    - run: pnpm check\n",
        "  test:\n    needs: [build, 'lint']\n",
        "  e2e:\n    needs: [\n      build,\n      \"test\" ]\n",
        "  deploy:\n    needs:\n      # the gate\n      - build\n      - \"e2e\" # last\n    steps: []\n",
        "  same:\n    needs:\n    - deploy\n",
    );
    assert!(check(text).is_empty(), "{:?}", check(text));
    let jobs = jobs(text);
    let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, ["build", "lint", "test", "e2e", "deploy", "same"]);
    assert!(needs(&jobs[0]).is_empty());
    assert_eq!(needs(&jobs[1]), ["build"]);
    assert_eq!(needs(&jobs[2]), ["build", "lint"]);
    assert_eq!(needs(&jobs[3]), ["build", "test"]);
    assert_eq!(needs(&jobs[4]), ["build", "e2e"]);
    assert_eq!(needs(&jobs[5]), ["deploy"]);
    for job in &jobs {
        for (need, at) in &job.needs {
            assert!(
                text[*at..]
                    .trim_start_matches(['"', '\''])
                    .starts_with(need.as_str())
            );
        }
    }
    assert_eq!(
        jobs[0].runs,
        [
            run("npm run build", "web"),
            run("cd sub\nnpm test", "./api"),
            run("npm run lint", "web"),
            run("yarn e2e", "web"),
        ]
    );
    assert_eq!(jobs[1].runs, [run("pnpm check", "tools")]);
    assert!(jobs[4].runs.is_empty());
}

#[test]
fn only_workflow_documents_are_workflows() {
    assert!(workflows("jobs:\n  a:\n    needs: nope\n").is_empty());
    assert!(workflows("on: push\njobs: [a]\n").is_empty());
    assert!(workflows("on: [push\n").is_empty());
    assert!(check("services:\n  a:\n    needs: nope\n").is_empty());
    let multi = workflows("kind: x\n---\non: push\njobs:\n  a:\n    needs: a2\n  a2: {}\n");
    assert_eq!(multi.len(), 1);
    assert_eq!(multi[0].namespace, "doc2.jobs");
}

#[test]
fn unknown_self_and_cyclic_needs_are_rejected_with_lines() {
    let head = "on: push\njobs:\n  build:\n    runs-on: x\n";
    let cases: [(&str, &str, u32); 7] = [
        (
            "  deploy:\n    needs: nonexistent_job\n",
            "job `deploy` needs unknown job `nonexistent_job` (jobs in this workflow: `build`, `deploy`)",
            6,
        ),
        (
            "  deploy:\n    needs: [build, missing]\n",
            "needs unknown job `missing`",
            6,
        ),
        (
            "  deploy:\n    needs:\n      - build\n      - 'missing'\n",
            "needs unknown job `missing`",
            8,
        ),
        (
            "  deploy:\n    needs: deploy\n",
            "job `deploy` needs itself",
            6,
        ),
        (
            "  deploy:\n    needs: [build]\n  a:\n    needs: b\n  b:\n    needs:\n      - a\n",
            "dependency cycle between jobs: `a` -> `b` -> `a`",
            8,
        ),
        (
            "  deploy:\n    needs: [build]\n  a:\n    needs: b\n  b:\n    needs:\n      - a\n",
            "dependency cycle between jobs: `b` -> `a` -> `b`",
            11,
        ),
        (
            "  a:\n    needs: c\n  b:\n    needs: a\n  c:\n    needs: [b]\n",
            "dependency cycle between jobs: `a` -> `c` -> `b` -> `a`",
            6,
        ),
    ];
    for (tail, needle, line) in cases {
        let text = format!("{head}{tail}");
        let issues = check(&text);
        let hit = issues.iter().find(|i| i.message.contains(needle));
        assert!(hit.is_some(), "{text:?}: {issues:?}");
        assert_eq!(
            hit.map(|i| crate::part::line_of(&text, i.offset)),
            Some(line),
            "{text:?}: {issues:?}"
        );
    }
    let ok = format!("{head}  test:\n    needs: build\n  deploy:\n    needs: [build, test]\n");
    assert!(check(&ok).is_empty());
    // Aliases are not resolved (no false positive); flow-list comments are not job ids.
    let tricky = format!(
        "{head}  test:\n    needs: &deps [build]\n  deploy:\n    needs: *deps\n  e2e:\n    needs: [\n      build, # first, really\n      test # then\n    ]\n  last:\n    needs:\n      - *deps\n      - e2e\n"
    );
    assert!(check(&tricky).is_empty(), "{:?}", check(&tricky));
    let jobs = jobs(&tricky);
    assert_eq!(needs(&jobs[2]), Vec::<&str>::new());
    assert_eq!(needs(&jobs[3]), ["build", "test"]);
    assert_eq!(needs(&jobs[4]), ["e2e"]);
}
