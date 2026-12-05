use meili_snap::{json_string, snapshot};
use std::sync::LazyLock;

use crate::common::{Server, Value};
use crate::json;

static DOCUMENTS: LazyLock<Value> = LazyLock::new(|| {
    json!([
        { "id": 1, "title": "Runs every morning" },
        { "id": 2, "title": "Running shoes" },
        { "id": 3, "title": "Run far away" },
        { "id": 4, "title": "Rune stone" },
    ])
});

fn ids(response: &Value) -> Vec<u64> {
    response["hits"].as_array().unwrap().iter().map(|hit| hit["id"].as_u64().unwrap()).collect()
}

#[actix_rt::test]
async fn enable_then_disable() {
    let server = Server::new_shared();
    let index = server.unique_index_with_prefix("test");

    let (response, _code) = index.add_documents(DOCUMENTS.clone(), None).await;
    server.wait_task(response.uid()).await.succeeded();

    // Without stemming only the exact word matches.
    index
        .search(json!({"q": "running"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![2]);
        })
        .await;

    let (response, code) = index
        .update_settings(json!({
            "stemming": { "enabled": true },
            "localizedAttributes": [{ "attributePatterns": ["*"], "locales": ["en"] }],
        }))
        .await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(json_string!(response["stemming"]), @r###"
    {
      "enabled": true,
      "disableOnAttributes": []
    }
    "###);

    // The other forms of the word now match and are highlighted, the exact form comes first.
    index
        .search(json!({"q": "running", "attributesToHighlight": ["title"]}), |response, code| {
            snapshot!(code, @"200 OK");
            snapshot!(json_string!(response["hits"]), @r###"
            [
              {
                "id": 2,
                "title": "Running shoes",
                "_formatted": {
                  "id": "2",
                  "title": "<em>Running</em> shoes"
                }
              },
              {
                "id": 1,
                "title": "Runs every morning",
                "_formatted": {
                  "id": "1",
                  "title": "<em>Runs</em> every morning"
                }
              },
              {
                "id": 3,
                "title": "Run far away",
                "_formatted": {
                  "id": "3",
                  "title": "<em>Run</em> far away"
                }
              }
            ]
            "###);
        })
        .await;

    // Documents added after the setting are stemmed too.
    let (response, _code) =
        index.add_documents(json!([{ "id": 5, "title": "The runner" }]), None).await;
    server.wait_task(response.uid()).await.succeeded();
    index
        .search(json!({"q": "runners"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![5]);
        })
        .await;

    let (response, code) = index.update_settings(json!({ "stemming": null })).await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();

    // A disabled stemming is shown with its defaults, like the typo tolerance.
    let (response, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    assert_eq!(response["stemming"], json!({ "enabled": false, "disableOnAttributes": [] }));

    index
        .search(json!({"q": "running"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![2]);
        })
        .await;
}

#[actix_rt::test]
async fn english_without_locales() {
    let server = Server::new_shared();
    let index = server.unique_index_with_prefix("test");

    let (response, _code) = index.add_documents(DOCUMENTS.clone(), None).await;
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index.update_settings(json!({ "stemming": { "enabled": true } })).await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();

    // No locale is declared in `localizedAttributes`: the words are assumed to be in English.
    index
        .search(json!({"q": "running"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![2, 1, 3]);
        })
        .await;

    // Declaring a locale replaces the English default.
    let (response, code) = index
        .update_settings(json!({
            "localizedAttributes": [{ "attributePatterns": ["*"], "locales": ["fr"] }],
        }))
        .await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();
    index
        .search(json!({"q": "running"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![2]);
        })
        .await;
}

#[actix_rt::test]
async fn invalid_value() {
    let server = Server::new_shared();
    let index = server.unique_index_with_prefix("test");

    let (response, code) = index.update_settings(json!({ "stemming": { "enabled": "eng" } })).await;
    snapshot!(code, @"400 Bad Request");
    snapshot!(json_string!(response), @r###"
    {
      "message": "Invalid value type at `.stemming.enabled`: expected a boolean, but found a string: `\"eng\"`",
      "code": "invalid_settings_stemming",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_stemming"
    }
    "###);
}

#[actix_rt::test]
async fn experimental_settings() {
    let server = Server::new_shared();
    let index = server.unique_index_with_prefix("test");

    let (response, _code) = index.add_documents(DOCUMENTS.clone(), None).await;
    server.wait_task(response.uid()).await.succeeded();
    let (response, code) = index
        .update_settings(json!({
            "stemming": { "enabled": true },
            "experimentalStemmingRankAsExact": true,
            "experimentalStemmingMaxVariants": 1,
        }))
        .await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(json_string!(response["experimentalStemmingRankAsExact"]), @"true");
    snapshot!(json_string!(response["experimentalStemmingMaxVariants"]), @"1");

    // "Running" and "Run" are at the same position and rank the same; one variant is kept.
    index
        .search(json!({"q": "runs"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response).len(), 2, "{response:?}");
        })
        .await;

    let (response, code) =
        index.update_settings(json!({ "experimentalStemmingMaxVariants": 0 })).await;
    assert_eq!("202", code.as_str(), "{response:?}");
    let task = server.wait_task(response.uid()).await.failed();
    snapshot!(json_string!(task["error"]["code"]), @r###""invalid_settings_experimental_stemming_max_variants""###);

    let (response, code) = index
        .update_settings(json!({
            "experimentalStemmingRankAsExact": null,
            "experimentalStemmingMaxVariants": null,
        }))
        .await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _code) = index.settings().await;
    assert!(response.get("experimentalStemmingRankAsExact").is_none(), "{response:?}");
    assert!(response.get("experimentalStemmingMaxVariants").is_none(), "{response:?}");
}

#[actix_rt::test]
async fn disable_on_attributes() {
    let server = Server::new_shared();
    let index = server.unique_index_with_prefix("test");

    let (response, _code) = index
        .add_documents(
            json!([
                { "id": 1, "title": "Running shoes", "description": "For the road" },
                { "id": 2, "title": "Road bike", "description": "Running smoothly" },
                { "id": 3, "title": "Runs daily", "description": "A habit" },
            ]),
            None,
        )
        .await;
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index
        .update_settings(json!({
            "stemming": { "enabled": true, "disableOnAttributes": ["description"] }
        }))
        .await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(json_string!(response["stemming"]), @r###"
    {
      "enabled": true,
      "disableOnAttributes": [
        "description"
      ]
    }
    "###);

    // "runs" matches "running" in the title, but not in the description.
    index
        .search(json!({"q": "runs"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![3, 1]);
        })
        .await;

    // Like the typo tolerance, the dedicated route patches the setting: `enabled` is kept.
    let (response, code) =
        index.update_settings_stemming(json!({ "disableOnAttributes": [] })).await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();
    index
        .search(json!({"q": "runs"}), |response, code| {
            snapshot!(code, @"200 OK");
            assert_eq!(ids(&response), vec![3, 1, 2]);
        })
        .await;

    // Resetting the setting disables stemming.
    let (response, code) = index.update_settings(json!({ "stemming": null })).await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _code) = index.settings().await;
    assert_eq!(response["stemming"], json!({ "enabled": false, "disableOnAttributes": [] }));
}
