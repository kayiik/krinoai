use super::*;

fn git(workspace: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(workspace)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn delivery_gate_checks_actual_commit_independence_and_positive_test_count() {
    let (s, dir) = route_store();
    let path = dir.path().join("repo");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q"]);
    git(&path, &["commit", "-qm", "reviewed", "--allow-empty"]);
    let sha = crate::worktree::head_sha(&path).unwrap();
    let workspace = path.to_str().unwrap();
    for case in [
        "missing",
        "rejected",
        "repair",
        "budget",
        "stale",
        "zero",
        "failed",
        "different",
        "self",
        "tamper",
        "moved",
        "ok",
    ] {
        let mut reviewer = task("independent-review", &["local-test"]);
        reviewer["role"] = json!(if case == "self" { "writer" } else { "analyst" });
        reviewer["permissions"] = json!("read-only");
        let mut spec = v2def(json!([task("implement",&[]),
            {"key":"local-test","kind":"script","depends_on":["implement"],"command":std::env::current_exe().unwrap()},
            reviewer,{"key":"delivery-gate","kind":"gate","depends_on":["independent-review"],
            "prompt":"Approve delivery?","artifact_input":"steps.independent-review",
            "gate_policy":{"evaluator":"operator","route_back_to":["implement"],"rule":{"kind":"verified_delivery"}}}
        ]));
        spec["max_attempts"] = json!(3);
        let def = routed(&s, spec);
        let run = s.start_workflow_run_checked(&def.id,workspace,&json!({"topic":"review"}),case,10,|_,w|
            Ok(Some(json!({"revision":w.revision,"definition":w.definition,"workspace":workspace})))).unwrap();
        let rounds = match case {
            "repair" => 2,
            "budget" => 3,
            _ => 1,
        };
        for iteration in 1..=rounds {
            let reject =
                case == "rejected" || case == "budget" || (case == "repair" && iteration == 1);
            if case == "repair" && iteration == 2 {
                git(&path, &["commit", "-qm", "corrected", "--allow-empty"]);
            }
            let sha = crate::worktree::head_sha(&path).unwrap();
            settle(
                &s,
                &run.id,
                "implement",
                &json!({"commit_sha":sha,"evidence":"Commit created and ready for review"})
                    .to_string(),
            );
            let id = step(&s, &run.id, "local-test")["id"].as_i64().unwrap();
            assert!(s.claim_script(id).unwrap());
            let checked = json!({"commit_sha":if case=="different" {"bad"} else {&sha},
            "passed":if case=="zero" {0} else {3}, "failed":if case=="failed" {1} else {0}})
            .to_string();
            s.finish_script(
                id,
                &json!({"exit_code":0,"timed_out":false,"stdout":checked,"output":null}),
                &checked,
                None,
            )
            .unwrap();
            s.advance_workflow_runs(32).unwrap();
            let report = json!({"commit_sha":if case=="stale" {"bad"} else {&sha},
            "verdict":if reject {"request_changes"} else {"approve"},
            "evidence":if case=="missing" {""} else {"edge case and regression test inspected"}});
            settle(&s, &run.id, "independent-review", &report.to_string());
            let gate = step(&s, &run.id, "delivery-gate");
            let decision = gate["decision_id"].as_str().unwrap();
            if case == "tamper" {
                let key = gate["artifact_id"].as_str().unwrap();
                let (_, file) = Store::artifact_row_in(&s.db(), key).unwrap();
                std::fs::write(file, b"{}").unwrap();
            }
            if case == "moved" {
                git(&path, &["commit", "-qm", "different", "--allow-empty"]);
            }
            let act =
                |action| s.decide_workflow_gate(&run.id, "delivery-gate", decision, action, 49);
            let out = act(GateAction::Approve {
                note: None,
                route: None,
            });
            if case == "ok" || (case == "repair" && iteration == 2) {
                assert_eq!(out.unwrap().status, "completed");
            } else {
                assert_eq!(
                    out.unwrap_err().code,
                    "DELIVERY_EVIDENCE_REQUIRED",
                    "{case}"
                );
                let approvals = s.gate_approvals(&run.id).unwrap();
                assert_eq!(approvals.len(), iteration - 1, "{case}");
                assert!(
                    approvals.iter().all(|a| a.decision == "request_changes"
                        && a.route_back_to_target.as_deref() == Some("implement")),
                    "{case}"
                );
                assert_eq!(step(&s, &run.id, "delivery-gate")["decision_id"], decision);
                if reject {
                    let back = act(GateAction::SendBack {
                        target_step: "implement".into(),
                        note: Some("Fix the defect".into()),
                        override_attempt_limit: iteration == 3,
                    });
                    if iteration == 3 {
                        assert_eq!(back.unwrap_err().code, "ATTEMPT_LIMIT_REACHED");
                        assert_eq!(step(&s, &run.id, "delivery-gate")["decision_id"], decision);
                    } else {
                        back.unwrap();
                        assert_eq!(step(&s, &run.id, "implement")["generation"], iteration + 1);
                        assert_eq!(
                            step(&s, &run.id, "independent-review")["generation"],
                            iteration + 1
                        );
                    }
                }
            }
        }
        if case == "moved" {
            git(&path, &["checkout", "--detach", &sha]);
        }
    }
}
