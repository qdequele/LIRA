//! The same requests against a server without search threads and a server with
//! four must give the same responses, errors included.

use actix_http::StatusCode;
use meilisearch::Opt;
use tempfile::TempDir;

use crate::common::{
    default_settings, Owned, Server, Value, DOCUMENTS, FRUITS_DOCUMENTS, NESTED_DOCUMENTS,
};
use crate::json;

struct Servers {
    sequential: Server<Owned>,
    threaded: Server<Owned>,
    _dirs: (TempDir, TempDir),
}

async fn server(threads: usize) -> (Server<Owned>, TempDir) {
    let dir = TempDir::new().unwrap();
    let options = Opt { experimental_search_threads: threads, ..default_settings(dir.path()) };
    let server = Server::new_with_options(options).await.unwrap();
    fill(&server).await;
    (server, dir)
}

async fn servers() -> Servers {
    let (sequential, dir_a) = server(0).await;
    let (threaded, dir_b) = server(4).await;
    Servers { sequential, threaded, _dirs: (dir_a, dir_b) }
}

fn facet_documents() -> Value {
    let documents: Vec<serde_json::Value> = (0..300u64)
        .map(|id| {
            let mut document = serde_json::Map::new();
            document.insert("id".into(), id.into());
            document.insert("name".into(), format!("item number {id}").into());
            for field in 0..10u64 {
                let value = format!("v{}", (id * (field + 3)) % (field + 5));
                document.insert(format!("f{field}"), value.into());
            }
            document.insert("price".into(), ((id * 37) % 101).into());
            serde_json::Value::Object(document)
        })
        .collect();
    Value(serde_json::Value::Array(documents))
}

async fn fill(server: &Server<Owned>) {
    let setups = [
        (
            "movies",
            DOCUMENTS.clone(),
            json!({
                "sortableAttributes": ["title"],
                "filterableAttributes": ["title", "color"],
                "rankingRules": ["sort", "words", "typo", "proximity", "attribute", "exactness"]
            }),
        ),
        ("fruits", FRUITS_DOCUMENTS.clone(), json!({ "filterableAttributes": ["BOOST"] })),
        (
            "nested",
            NESTED_DOCUMENTS.clone(),
            json!({
                "filterableAttributes": ["father", "doggos.age"],
                "sortableAttributes": ["doggos.age"]
            }),
        ),
        (
            "facets",
            facet_documents(),
            json!({
                "filterableAttributes": ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "price"],
                "sortableAttributes": ["price"]
            }),
        ),
    ];
    for (uid, documents, settings) in setups {
        let index = server.index(uid);
        let (task, code) = index.add_documents(documents, None).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{task}");
        server.wait_task(task.uid()).await.succeeded();
        let (task, code) = index.update_settings(settings).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{task}");
        server.wait_task(task.uid()).await.succeeded();
    }
}

/// Removes what changes from one run to the next.
fn normalize(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove("processingTimeMs");
            map.remove("requestUid");
            map.remove("performanceDetails");
            map.values_mut().for_each(normalize);
        }
        serde_json::Value::Array(values) => values.iter_mut().for_each(normalize),
        _ => (),
    }
}

impl Servers {
    async fn multi_search(&self, body: Value) -> (Value, StatusCode) {
        let (mut sequential, sequential_code) = self.sequential.multi_search(body.clone()).await;
        let (mut threaded, threaded_code) = self.threaded.multi_search(body).await;
        normalize(&mut sequential.0);
        normalize(&mut threaded.0);
        assert_eq!(sequential_code, threaded_code, "{sequential:#}\n{threaded:#}");
        assert_eq!(sequential, threaded);
        (sequential, sequential_code)
    }

    async fn update_settings(&self, uid: &str, settings: Value) {
        for server in [&self.sequential, &self.threaded] {
            let (task, code) = server.index(uid).update_settings(settings.clone()).await;
            assert_eq!(code, StatusCode::ACCEPTED, "{task}");
            server.wait_task(task.uid()).await.succeeded();
        }
    }

    async fn search(&self, uid: &str, body: Value) -> (Value, StatusCode) {
        let (mut sequential, sequential_code) =
            self.sequential.index(uid).search_post(body.clone()).await;
        let (mut threaded, threaded_code) = self.threaded.index(uid).search_post(body).await;
        normalize(&mut sequential.0);
        normalize(&mut threaded.0);
        assert_eq!(sequential_code, threaded_code, "{sequential:#}\n{threaded:#}");
        assert_eq!(sequential, threaded);
        (sequential, sequential_code)
    }
}

#[actix_rt::test]
async fn multi_search_gives_the_same_results() {
    let servers = servers().await;
    let (response, code) = servers
        .multi_search(json!({"queries": [
            {"indexUid": "movies", "q": "glass"},
            {"indexUid": "movies", "q": "", "sort": ["title:desc"], "limit": 3},
            {"indexUid": "fruits", "q": "apple", "filter": "BOOST = true"},
            {"indexUid": "nested", "q": "", "filter": "doggos.age > 3", "facets": ["father"]},
            {"indexUid": "facets", "q": "item", "facets": ["f0", "f1", "f2"], "offset": 5, "limit": 4},
            {"indexUid": "facets", "q": "", "filter": "price < 20", "sort": ["price:asc"]},
            {"indexUid": "movies", "q": "pésti", "showRankingScore": true},
            {"indexUid": "nested", "q": "pesti", "attributesToHighlight": ["*"]},
        ]}))
        .await;
    assert_eq!(code, StatusCode::OK, "{response:#}");
    assert_eq!(response["results"].as_array().unwrap().len(), 8);
}

#[actix_rt::test]
async fn multi_search_reports_the_first_failing_query() {
    let servers = servers().await;
    let (response, code) = servers
        .multi_search(json!({"queries": [
            {"indexUid": "movies", "q": "glass"},
            {"indexUid": "fruits", "q": "apple"},
            {"indexUid": "movies", "filter": "unknown = 3"},
            {"indexUid": "nested", "q": "pesti"},
            {"indexUid": "facets", "q": "item"},
            {"indexUid": "does-not-exist", "q": "anything"},
        ]}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{response:#}");
    let message = response["message"].as_str().unwrap();
    assert!(message.starts_with("Inside `.queries[2]`"), "{message}");
}

#[actix_rt::test]
async fn federated_search_gives_the_same_results() {
    let servers = servers().await;
    let (response, code) = servers
        .multi_search(json!({
            "federation": {
                "limit": 20,
                "facetsByIndex": {
                    "movies": ["color"],
                    "nested": ["father"],
                    "facets": ["f0", "f3", "price"]
                },
                "mergeFacets": {}
            },
            "queries": [
                {"indexUid": "movies", "q": "", "federationOptions": {"weight": 0.5}},
                {"indexUid": "nested", "q": "", "federationOptions": {"weight": 1.2}},
                {"indexUid": "facets", "q": "item"},
                {"indexUid": "facets", "q": "number", "filter": "price > 50"},
                {"indexUid": "fruits", "q": "apple", "federationOptions": {"weight": 2.0}},
            ]
        }))
        .await;
    assert_eq!(code, StatusCode::OK, "{response:#}");
    assert!(!response["hits"].as_array().unwrap().is_empty());
    assert!(response["facetDistribution"].is_object(), "{response:#}");
}

#[actix_rt::test]
async fn federated_search_gives_the_same_facets_by_index() {
    let servers = servers().await;
    let (response, code) = servers
        .multi_search(json!({
            "federation": {
                "facetsByIndex": {
                    "movies": ["title", "color"],
                    "facets": ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "price"]
                }
            },
            "queries": [
                {"indexUid": "movies", "q": "a"},
                {"indexUid": "facets", "q": ""},
            ]
        }))
        .await;
    assert_eq!(code, StatusCode::OK, "{response:#}");
}

#[actix_rt::test]
async fn federated_search_reports_the_same_errors() {
    let servers = servers().await;

    // A bad filter in the first query of one index and an unknown index after it.
    let (response, code) = servers
        .multi_search(json!({
            "federation": {},
            "queries": [
                {"indexUid": "movies", "q": "glass"},
                {"indexUid": "nested", "filter": "unknown = 3"},
                {"indexUid": "does-not-exist", "q": "anything"},
            ]
        }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{response:#}");

    // Sorts in opposite directions, which two indexes cannot merge.
    let (response, code) = servers
        .multi_search(json!({
            "federation": {},
            "queries": [
                {"indexUid": "movies", "q": "", "sort": ["title:asc"]},
                {"indexUid": "facets", "q": "", "sort": ["price:desc"]},
                {"indexUid": "nested", "q": "", "sort": ["doggos.age:asc"]},
            ]
        }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{response:#}");

    // A facet that is not filterable in one index.
    let (response, code) = servers
        .multi_search(json!({
            "federation": {"facetsByIndex": {"movies": ["color"], "facets": ["name"]}},
            "queries": [
                {"indexUid": "movies", "q": ""},
                {"indexUid": "facets", "q": ""},
            ]
        }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{response:#}");

    // Merged facets whose value order differs between indexes.
    let (response, code) = servers
        .multi_search(json!({
            "federation": {"facetsByIndex": {"movies": ["color"], "nested": ["father"]}, "mergeFacets": {}},
            "queries": [
                {"indexUid": "movies", "q": ""},
                {"indexUid": "nested", "q": ""},
            ]
        }))
        .await;
    assert!(code == StatusCode::OK || code == StatusCode::BAD_REQUEST, "{response:#}");
}

#[actix_rt::test]
async fn facets_give_the_same_distribution_and_stats() {
    let servers = servers().await;
    for sort in ["count", "alpha"] {
        servers
            .update_settings("facets", json!({"faceting": {"sortFacetValuesBy": {"*": sort}}}))
            .await;
        let (response, code) = servers.search("facets", json!({"q": "", "facets": ["*"]})).await;
        assert_eq!(code, StatusCode::OK, "{response:#}");
        assert_eq!(response["facetDistribution"].as_object().unwrap().len(), 11);
        assert!(response["facetStats"]["price"].is_object(), "{response:#}");
    }

    let (response, code) =
        servers.search("facets", json!({"q": "", "facets": ["f0", "unknown"]})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{response:#}");
}

#[actix_rt::test]
async fn performance_details_have_the_same_steps() {
    let servers = servers().await;
    let federated = json!({
        "federation": {"facetsByIndex": {"facets": ["f0", "f1"]}, "showPerformanceDetails": true},
        "queries": [
            {"indexUid": "movies", "q": "glass"},
            {"indexUid": "facets", "q": "item"},
        ]
    });
    let multi = json!({
        "queries": [
            {"indexUid": "movies", "q": "glass", "showPerformanceDetails": true},
            {"indexUid": "facets", "q": "item", "facets": ["f0", "f1"], "showPerformanceDetails": true},
        ]
    });
    fn steps(details: &serde_json::Value) -> Vec<String> {
        let mut steps: Vec<String> = details
            .as_object()
            .map(|details| details.keys().cloned().collect())
            .unwrap_or_default();
        steps.sort();
        steps
    }

    let (sequential, code) = servers.sequential.multi_search(federated.clone()).await;
    assert_eq!(code, StatusCode::OK, "{sequential:#}");
    let (threaded, _) = servers.threaded.multi_search(federated).await;
    assert!(!steps(&sequential["performanceDetails"]).is_empty(), "{sequential:#}");
    assert_eq!(steps(&sequential["performanceDetails"]), steps(&threaded["performanceDetails"]));

    let (sequential, code) = servers.sequential.multi_search(multi.clone()).await;
    assert_eq!(code, StatusCode::OK, "{sequential:#}");
    let (threaded, _) = servers.threaded.multi_search(multi).await;
    for i in 0..2 {
        let sequential = &sequential["results"][i]["performanceDetails"];
        let threaded = &threaded["results"][i]["performanceDetails"];
        assert!(!steps(sequential).is_empty());
        assert_eq!(steps(sequential), steps(threaded));
    }
}
