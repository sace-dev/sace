//! `list` caps an unscoped listing at 500 paths; a prefix lifts the cap, an explicit limit wins.

use super::{mock_reply, run};
use serde_json::json;

#[test]
fn list_defaults_to_500_without_prefix_unlimited_with_prefix_and_honors_explicit_limit() {
    let default_reply = run(&json!({"steps": [{"op": "list"}]}), |tool, params| {
        assert_eq!(tool, "list_containers");
        assert_eq!(params["inventory"], json!(true));
        assert_eq!(params["limit"], json!(500));
        mock_reply(
            json!({"containers": [{"path": "a.rs"}], "returned": 1, "total": 1, "truncated": false}),
        )
    });
    assert!(default_reply.ok, "{:?}", default_reply.result);

    let prefixed_reply = run(
        &json!({"steps": [{"op": "list", "prefix": "frontend/"}]}),
        |tool, params| {
            assert_eq!(tool, "list_containers");
            assert_eq!(params["inventory"], json!(true));
            assert!(
                params.get("limit").is_none(),
                "prefixed list should not cap at 500: {params}"
            );
            mock_reply(
                json!({"containers": [{"path": "frontend/a.sal"}], "returned": 1, "total": 1, "truncated": false}),
            )
        },
    );
    assert!(prefixed_reply.ok, "{:?}", prefixed_reply.result);

    let explicit_reply = run(
        &json!({"steps": [{"op": "list", "prefix": "frontend/", "limit": 1}]}),
        |tool, params| {
            assert_eq!(tool, "list_containers");
            assert_eq!(params["limit"], json!(1));
            mock_reply(
                json!({"containers": [{"path": "frontend/a.sal"}], "returned": 1, "total": 5, "truncated": true}),
            )
        },
    );
    assert!(explicit_reply.ok, "{:?}", explicit_reply.result);
    let step = &explicit_reply.result["steps"][0]["result"];
    assert_eq!(step["returned"], 1);
    assert_eq!(step["total"], 5);
    assert_eq!(step["truncated"], true);
}
