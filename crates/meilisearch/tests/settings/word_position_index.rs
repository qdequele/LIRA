//! `wordPosition.index: whenNeeded`: the word positions are stored only when a ranking
//! rule reads them.

use meili_snap::{json_string, snapshot};

use crate::common::Server;
use crate::json;

const DOCUMENTS: &str = r#"[
    { "id": 1, "title": "red apple pie", "text": "the best pie of the summer" },
    { "id": 2, "title": "apple", "text": "a red pie and a green apple" },
    { "id": 3, "title": "winter", "text": "pie apple red" },
    { "id": 4, "title": "pie", "text": "an apple, then a red apple pie" }
]"#;

async fn create_index<'a>(
    server: &'a Server<crate::common::Shared>,
    settings: crate::common::Value,
) -> crate::common::index::Index<'a> {
    let index = server.unique_index();
    let documents: serde_json::Value = serde_json::from_str(DOCUMENTS).unwrap();
    let (task, _) = index.add_documents(documents.into(), None).await;
    server.wait_task(task.uid()).await.succeeded();
    let (response, code) = index.update_settings(settings).await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();
    index
}

async fn hits(index: &crate::common::index::Index<'_>, query: &str) -> String {
    let (response, code) = index
        .search_post(
            json!({ "q": query, "attributesToRetrieve": ["id"], "showRankingScore": true }),
        )
        .await;
    assert_eq!("200", code.as_str(), "{response:?}");
    json_string!(response["hits"]).to_string()
}

#[actix_rt::test]
async fn settings() {
    let server = Server::new_shared();
    let index = create_index(server, json!({ "rankingRules": ["words", "typo"] })).await;

    // An index that does not use it shows the setting as in Meilisearch.
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["wordPosition"]), @r#"
    {
      "enabled": true
    }
    "#);

    let (response, code) =
        index.update_settings(json!({ "wordPosition": { "index": "whenNeeded" } })).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["wordPosition"]), @r#"
    {
      "enabled": true,
      "index": "whenNeeded"
    }
    "#);

    // Setting `enabled` alone keeps the index mode.
    let url = format!("/indexes/{}/settings/word-position", index.uid);
    let (response, code) = server.service.patch(url.clone(), json!({ "enabled": false })).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["wordPosition"]), @r#"
    {
      "enabled": false,
      "index": "whenNeeded"
    }
    "#);

    let (response, code) =
        index.update_settings(json!({ "wordPosition": { "index": "sometimes" } })).await;
    snapshot!(code, @"400 Bad Request");
    snapshot!(json_string!(response), @r#"
    {
      "message": "Unknown value `sometimes` at `.wordPosition.index`: expected one of `always`, `whenNeeded`",
      "code": "invalid_settings_word_position",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_word_position"
    }
    "#);

    let (response, code) = server.service.patch(url, json!({ "index": "always" })).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["wordPosition"]), @r#"
    {
      "enabled": false
    }
    "#);

    let (response, code) =
        index.update_settings(json!({ "wordPosition": { "index": "whenNeeded" } })).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, code) = index.delete_settings().await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["wordPosition"]), @r#"
    {
      "enabled": true
    }
    "#);
}

/// The searches of an index that stores the positions only when needed are those of an
/// index that always stores them, with rules that do not read them and after a settings
/// change adds the rules that do.
#[actix_rt::test]
async fn same_results() {
    let server = Server::new_shared();
    let rules = json!(["words", "typo", "proximity", "attributeRank", "sort"]);
    let always = create_index(server, json!({ "rankingRules": rules })).await;
    let when_needed = create_index(
        server,
        json!({ "rankingRules": rules, "wordPosition": { "index": "whenNeeded" } }),
    )
    .await;

    for query in ["apple pie", "red apple", "pie", "appl"] {
        assert_eq!(hits(&always, query).await, hits(&when_needed, query).await, "{query}");
    }

    let default_rules =
        json!(["words", "typo", "proximity", "attributeRank", "sort", "wordPosition", "exactness"]);
    for index in [&always, &when_needed] {
        let (response, _) = index.update_settings(json!({ "rankingRules": default_rules })).await;
        server.wait_task(response.uid()).await.succeeded();
    }
    for query in ["apple pie", "red apple", "pie", "appl"] {
        assert_eq!(hits(&always, query).await, hits(&when_needed, query).await, "{query}");
    }
    let apple_pie = hits(&when_needed, "apple pie").await;
    snapshot!(apple_pie, @r#"
    [
      {
        "id": 1,
        "_rankingScore": 0.9894179894179894
      },
      {
        "id": 4,
        "_rankingScore": 0.9894179894179894
      },
      {
        "id": 3,
        "_rankingScore": 0.906084656084656
      },
      {
        "id": 2,
        "_rankingScore": 0.7433862433862434
      }
    ]
    "#);
}
