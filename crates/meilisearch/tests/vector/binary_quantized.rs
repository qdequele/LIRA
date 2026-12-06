use meili_snap::{json_string, snapshot};

use crate::common::{GetAllDocumentsOptions, Server};
use crate::json;
use crate::vector::generate_default_user_provided_documents;

#[actix_rt::test]
async fn retrieve_binary_quantize_status_in_the_settings() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3}"#);

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": false,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":false}"#);

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":true}"#);
}

#[actix_rt::test]
async fn binary_quantize_before_sending_documents() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let documents = json!([
      {"id": 0, "name": "kefir", "_vectors": { "manual": [-1.2, -2.3, 3.2] }},
      {"id": 1, "name": "echo", "_vectors": { "manual": [2.5, 1.5, -130] }},
    ]);
    let (value, code) = index.add_documents(documents, None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    // Make sure the documents are binary quantized
    let (documents, _code) = index
        .get_all_documents(GetAllDocumentsOptions { retrieve_vectors: true, ..Default::default() })
        .await;
    snapshot!(json_string!(documents), @r###"
    {
      "results": [
        {
          "id": 0,
          "name": "kefir",
          "_vectors": {
            "manual": {
              "embeddings": [
                [
                  0.0,
                  0.0,
                  1.0
                ]
              ],
              "regenerate": false
            }
          }
        },
        {
          "id": 1,
          "name": "echo",
          "_vectors": {
            "manual": {
              "embeddings": [
                [
                  1.0,
                  1.0,
                  0.0
                ]
              ],
              "regenerate": false
            }
          }
        }
      ],
      "offset": 0,
      "limit": 20,
      "total": 2
    }
    "###);
}

#[actix_rt::test]
async fn binary_quantize_after_sending_documents() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let documents = json!([
      {"id": 0, "name": "kefir", "_vectors": { "manual": [-1.2, -2.3, 3.2] }},
      {"id": 1, "name": "echo", "_vectors": { "manual": [2.5, 1.5, -130] }},
    ]);
    let (value, code) = index.add_documents(documents, None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    // Make sure the documents are binary quantized
    let (documents, _code) = index
        .get_all_documents(GetAllDocumentsOptions { retrieve_vectors: true, ..Default::default() })
        .await;
    snapshot!(json_string!(documents), @r###"
    {
      "results": [
        {
          "id": 0,
          "name": "kefir",
          "_vectors": {
            "manual": {
              "embeddings": [
                [
                  0.0,
                  0.0,
                  1.0
                ]
              ],
              "regenerate": false
            }
          }
        },
        {
          "id": 1,
          "name": "echo",
          "_vectors": {
            "manual": {
              "embeddings": [
                [
                  1.0,
                  1.0,
                  0.0
                ]
              ],
              "regenerate": false
            }
          }
        }
      ],
      "offset": 0,
      "limit": 20,
      "total": 2
    }
    "###);
}

#[actix_rt::test]
async fn try_to_disable_binary_quantization() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": false,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    let ret = server.wait_task(response.uid()).await;
    snapshot!(json_string!(ret, { ".uid" => "[uid]", ".batchUid" => "[batch_uid]", ".duration" => "[duration]", ".enqueuedAt" => "[date]", ".finishedAt" => "[date]", ".startedAt" => "[date]" }), @r#"
    {
      "uid": "[uid]",
      "batchUid": "[batch_uid]",
      "indexUid": "[uuid]",
      "status": "failed",
      "type": "settingsUpdate",
      "canceledBy": null,
      "details": {
        "embedders": {
          "manual": {
            "source": "userProvided",
            "dimensions": 3,
            "binaryQuantized": false
          }
        }
      },
      "error": {
        "message": "Index `[uuid]`: `.embedders.manual.binaryQuantized`: Cannot disable the binary quantization.\n - Note: Binary quantization is a lossy operation that cannot be reverted.\n - Hint: Add a new embedder that is non-quantized and regenerate the vectors.",
        "code": "invalid_settings_embedders",
        "type": "invalid_request",
        "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
      },
      "duration": "[duration]",
      "enqueuedAt": "[date]",
      "startedAt": "[date]",
      "finishedAt": "[date]"
    }
    "#);
}

#[actix_rt::test]
async fn binary_quantize_clear_documents() {
    let server = Server::new().await;
    let index = generate_default_user_provided_documents(&server).await;

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (value, _code) = index.clear_all_documents().await;
    server.wait_task(value.uid()).await.succeeded();

    // Make sure the documents DB has been cleared
    let (documents, _code) = index
        .get_all_documents(GetAllDocumentsOptions { retrieve_vectors: true, ..Default::default() })
        .await;
    snapshot!(json_string!(documents), @r###"
    {
      "results": [],
      "offset": 0,
      "limit": 20,
      "total": 0
    }
    "###);

    // Make sure the vector DB has been cleared
    let (documents, _code) =
        index.search_post(json!({ "hybrid": { "embedder": "manual" }, "vector": [1, 1, 1] })).await;
    snapshot!(json_string!(documents, { ".processingTimeMs" => "[duration]", ".requestUid" => "[uuid]" }), @r###"
    {
      "hits": [],
      "query": "",
      "processingTimeMs": "[duration]",
      "limit": 20,
      "offset": 0,
      "estimatedTotalHits": 0,
      "requestUid": "[uuid]",
      "semanticHitCount": 0
    }
    "###);
}

#[actix_rt::test]
async fn remove_binary_quantized_embedder() {
    let server = Server::new().await;
    let index = server.index("doggo");

    // 1. Insert documents without embeddings
    let documents = json!([
      {"id": 0, "name": "kefir", "_vectors": { "default": [1.0, 2.0, 3.0] }},
      {"id": 1, "name": "echo", "_vectors": { "default": [-1.0, 0.5, -2.0] }},
    ]);
    let (value, code) = index.add_documents(documents, None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    // 2. Set userProvided embedder with binaryQuantized
    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "default": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    // 3. Remove the embedder by setting it to null
    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "default": null
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    // BUG: this triggers an internal error.
    // Once the bug is fixed this task should succeed.
    server.wait_task(response.uid()).await.succeeded();
}

/// The three documents have the same binary quantization (every component is
/// positive), so the Hamming distance cannot tell them apart; their cosine
/// distances to `[1, 1, 1]` are all different.
fn documents_with_equal_quantization() -> crate::common::Value {
    json!([
      {"id": 0, "name": "far", "_vectors": { "manual": [0.1, 0.1, 5.0] }},
      {"id": 1, "name": "near", "_vectors": { "manual": [3.0, 0.5, 0.5] }},
      {"id": 2, "name": "exact", "_vectors": { "manual": [1.0, 1.0, 1.0] }},
    ])
}

async fn search_names_and_scores(index: &crate::common::index::Index<'_>) -> crate::common::Value {
    let (response, code) = index
        .search_post(json!({
            "vector": [1, 1, 1],
            "hybrid": {"semanticRatio": 1.0, "embedder": "manual"},
            "showRankingScore": true,
            "attributesToRetrieve": ["name"],
        }))
        .await;
    snapshot!(code, @"200 OK");
    crate::common::Value(response["hits"].clone())
}

#[actix_rt::test]
async fn rescore_orders_quantized_results_by_exact_distance() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
                  "rescore": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":true,"rescore":true}"#);

    let (value, code) = index.add_documents(documents_with_equal_quantization(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    // Ranked by cosine on the full-precision vectors, with cosine scores.
    let hits = search_names_and_scores(&index).await;
    snapshot!(json_string!(hits), @r#"
    [
      {
        "name": "exact",
        "_rankingScore": 1.0
      },
      {
        "name": "near",
        "_rankingScore": 0.874634325504303
      },
      {
        "name": "far",
        "_rankingScore": 0.8001021146774292
      }
    ]
    "#);

    // The full-precision vectors are returned instead of the quantized ones.
    let (documents, _code) = index
        .get_all_documents(GetAllDocumentsOptions { retrieve_vectors: true, ..Default::default() })
        .await;
    snapshot!(json_string!(documents["results"][0]["_vectors"]), @r#"
    {
      "manual": {
        "embeddings": [
          [
            0.10000000149011612,
            0.10000000149011612,
            5.0
          ]
        ],
        "regenerate": false
      }
    }
    "#);
}

#[actix_rt::test]
async fn quantized_results_without_rescore_are_tied() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (value, code) = index.add_documents(documents_with_equal_quantization(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    let hits = search_names_and_scores(&index).await;
    snapshot!(json_string!(hits), @r#"
    [
      {
        "name": "far",
        "_rankingScore": 1.0
      },
      {
        "name": "near",
        "_rankingScore": 1.0
      },
      {
        "name": "exact",
        "_rankingScore": 1.0
      }
    ]
    "#);
}

#[actix_rt::test]
async fn quantizing_with_rescore_keeps_the_vectors_already_sent() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (value, code) = index.add_documents(documents_with_equal_quantization(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
                  "rescore": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let hits = search_names_and_scores(&index).await;
    snapshot!(json_string!(hits), @r#"
    [
      {
        "name": "exact",
        "_rankingScore": 1.0
      },
      {
        "name": "near",
        "_rankingScore": 0.874634325504303
      },
      {
        "name": "far",
        "_rankingScore": 0.8001021146774292
      }
    ]
    "#);
}

#[actix_rt::test]
async fn try_to_change_rescore_after_quantization() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "rescore": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    let ret = server.wait_task(response.uid()).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.rescore`: Cannot change `rescore` once the embedder is quantized.\n - Note: Quantization discards the full-precision vectors that rescoring needs.\n - Hint: Add a new embedder with `rescore` and its quantization set together, and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);
}

/// The query is not quantized: two documents that differ from its signs by one
/// bit each are told apart by the size of the query's values.
#[actix_rt::test]
async fn binary_search_keeps_the_precision_of_the_query() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": {
                  "source": "userProvided",
                  "dimensions": 3,
                  "binaryQuantized": true,
              }
          },
        }))
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();

    // The signs of the query are (+, +, -).
    let (value, code) = index
        .add_documents(
            json!([
              {"id": 0, "name": "differs where the query is small", "_vectors": {"manual": [1.0, -1.0, -1.0]}},
              {"id": 1, "name": "differs where the query is large", "_vectors": {"manual": [-1.0, 1.0, -1.0]}},
              {"id": 2, "name": "same signs", "_vectors": {"manual": [1.0, 1.0, -1.0]}},
            ]),
            None,
        )
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    let (response, code) = index
        .search_post(json!({
            "vector": [5.0, 0.1, -0.1],
            "hybrid": {"semanticRatio": 1.0, "embedder": "manual"},
            "showRankingScore": true,
            "attributesToRetrieve": ["name"],
        }))
        .await;
    snapshot!(code, @"200 OK");
    snapshot!(json_string!(response["hits"]), @r#"
    [
      {
        "name": "same signs",
        "_rankingScore": 0.99062979221344
      },
      {
        "name": "differs where the query is small",
        "_rankingScore": 0.9900887608528136
      },
      {
        "name": "differs where the query is large",
        "_rankingScore": 0.9635773301124572
      }
    ]
    "#);
}
