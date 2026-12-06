use meili_snap::{json_string, snapshot};

use crate::common::index::Index;
use crate::common::{GetAllDocumentsOptions, Server, Value};
use crate::json;

/// The cosine distances of the three vectors to `[1, 1, 1]` are all different.
fn documents() -> Value {
    json!([
      {"id": 0, "name": "far", "_vectors": { "manual": [0.1, 0.1, 5.0] }},
      {"id": 1, "name": "near", "_vectors": { "manual": [3.0, 0.5, 0.5] }},
      {"id": 2, "name": "exact", "_vectors": { "manual": [1.0, 1.0, 1.0] }},
    ])
}

async fn search_names_and_scores(index: &Index<'_>) -> Value {
    let (response, code) = index
        .search_post(json!({
            "vector": [1, 1, 1],
            "hybrid": {"semanticRatio": 1.0, "embedder": "manual"},
            "showRankingScore": true,
            "attributesToRetrieve": ["name"],
        }))
        .await;
    snapshot!(code, @"200 OK");
    Value(response["hits"].clone())
}

/// Sets the `manual` embedder, with `settings` on top of its source and dimensions,
/// and returns the finished task.
async fn set_embedder(
    server: &Server<crate::common::Shared>,
    index: &Index<'_>,
    settings: Value,
) -> Value {
    let mut embedder = json!({ "source": "userProvided", "dimensions": 3 });
    for (key, value) in settings.as_object().unwrap() {
        embedder[key.as_str()] = value.clone();
    }
    let (response, code) =
        index.update_settings(json!({ "embedders": { "manual": embedder.0 } })).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await
}

#[actix_rt::test]
async fn scalar_quantization_orders_results_by_cosine() {
    let server = Server::new_shared();
    let index = server.unique_index();

    set_embedder(server, &index, json!({ "quantization": "scalar" })).await.succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":false,"quantization":"scalar"}"#);

    let (value, code) = index.add_documents(documents(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    // Unlike with the binary quantization, the three documents are told apart.
    let hits = search_names_and_scores(&index).await;
    snapshot!(json_string!(hits), @r#"
    [
      {
        "name": "exact",
        "_rankingScore": 1.0
      },
      {
        "name": "near",
        "_rankingScore": 0.8740512728691101
      },
      {
        "name": "far",
        "_rankingScore": 0.8021447658538818
      }
    ]
    "#);

    // The vectors are read back from one byte per dimension.
    let (documents, _code) = index
        .get_all_documents(GetAllDocumentsOptions { retrieve_vectors: true, ..Default::default() })
        .await;
    snapshot!(json_string!(documents["results"][0]["_vectors"]), @r#"
    {
      "manual": {
        "embeddings": [
          [
            0.11811023950576782,
            0.11811023950576782,
            5.0
          ]
        ],
        "regenerate": false
      }
    }
    "#);
}

#[actix_rt::test]
async fn scalar_quantization_with_rescore_keeps_the_exact_vectors() {
    let server = Server::new_shared();
    let index = server.unique_index();

    set_embedder(
        server,
        &index,
        json!({ "quantization": "scalar", "rescore": true, "oversampling": 2.5 }),
    )
    .await
    .succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":false,"quantization":"scalar","rescore":true,"oversampling":2.5}"#);

    let (value, code) = index.add_documents(documents(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    // The scores are the cosine scores of the full-precision vectors.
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
async fn scalar_quantizing_keeps_the_vectors_already_sent() {
    let server = Server::new_shared();
    let index = server.unique_index();

    set_embedder(server, &index, json!({})).await.succeeded();

    let (value, code) = index.add_documents(documents(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    set_embedder(server, &index, json!({ "quantization": "scalar" })).await.succeeded();

    let hits = search_names_and_scores(&index).await;
    snapshot!(json_string!(hits), @r#"
    [
      {
        "name": "exact",
        "_rankingScore": 1.0
      },
      {
        "name": "near",
        "_rankingScore": 0.8740512728691101
      },
      {
        "name": "far",
        "_rankingScore": 0.8021447658538818
      }
    ]
    "#);

    // Documents added once quantized are searched with the others.
    let (value, code) = index
        .add_documents(
            json!([{"id": 3, "name": "opposite", "_vectors": { "manual": [-1.0, -1.0, -1.0] }}]),
            None,
        )
        .await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    let hits = search_names_and_scores(&index).await;
    snapshot!(json_string!(hits), @r#"
    [
      {
        "name": "exact",
        "_rankingScore": 1.0
      },
      {
        "name": "near",
        "_rankingScore": 0.8740512728691101
      },
      {
        "name": "far",
        "_rankingScore": 0.8021447658538818
      },
      {
        "name": "opposite",
        "_rankingScore": 0.0
      }
    ]
    "#);
}

#[actix_rt::test]
async fn binary_quantization_has_two_spellings() {
    let server = Server::new_shared();
    let index = server.unique_index();

    set_embedder(server, &index, json!({ "quantization": "binary" })).await.succeeded();

    let (settings, code) = index.settings().await;
    snapshot!(code, @"200 OK");
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":true,"quantization":"binary"}"#);

    let (value, code) = index.add_documents(documents(), None).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(value.uid()).await.succeeded();

    // The three documents have the same sign in every dimension.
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

    // Saying the same thing with the other setting changes nothing.
    set_embedder(server, &index, json!({ "binaryQuantized": true })).await.succeeded();
    let (settings, _code) = index.settings().await;
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":true,"quantization":"binary"}"#);
}

#[actix_rt::test]
async fn quantization_and_binary_quantized_must_agree() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let ret =
        set_embedder(server, &index, json!({ "quantization": "scalar", "binaryQuantized": true }))
            .await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual`: `quantization` is `scalar` but `binaryQuantized` is `true`.\n - Note: `binaryQuantized: true` means the same as `quantization: \"binary\"`.\n - Hint: Set only one of the two.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    let ret =
        set_embedder(server, &index, json!({ "quantization": "binary", "binaryQuantized": false }))
            .await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual`: `quantization` is `binary` but `binaryQuantized` is `false`.\n - Note: `binaryQuantized: true` means the same as `quantization: \"binary\"`.\n - Hint: Set only one of the two.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    set_embedder(server, &index, json!({ "quantization": "scalar", "binaryQuantized": false }))
        .await
        .succeeded();
    let (settings, _code) = index.settings().await;
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":false,"quantization":"scalar"}"#);
}

#[actix_rt::test]
async fn try_to_change_the_quantization() {
    let server = Server::new_shared();
    let index = server.unique_index();

    set_embedder(server, &index, json!({ "quantization": "scalar" })).await.succeeded();

    let ret = set_embedder(server, &index, json!({ "quantization": "none" })).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.quantization`: Cannot change the quantization from `scalar` to `none`.\n - Note: Quantization is a lossy operation that cannot be reverted.\n - Hint: Add a new embedder with the quantization you want and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    let ret = set_embedder(server, &index, json!({ "quantization": null })).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.quantization`: Cannot change the quantization from `scalar` to `none`.\n - Note: Quantization is a lossy operation that cannot be reverted.\n - Hint: Add a new embedder with the quantization you want and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    let ret = set_embedder(server, &index, json!({ "binaryQuantized": true })).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.quantization`: Cannot change the quantization from `scalar` to `binary`.\n - Note: Quantization is a lossy operation that cannot be reverted.\n - Hint: Add a new embedder with the quantization you want and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    let ret = set_embedder(server, &index, json!({ "rescore": true })).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.rescore`: Cannot change `rescore` once the embedder is quantized.\n - Note: Quantization discards the full-precision vectors that rescoring needs.\n - Hint: Add a new embedder with `rescore` and its quantization set together, and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    // Settings that do not change the quantization are accepted.
    set_embedder(server, &index, json!({ "binaryQuantized": false })).await.succeeded();
    set_embedder(server, &index, json!({ "quantization": "scalar", "oversampling": 4 }))
        .await
        .succeeded();
    let (settings, _code) = index.settings().await;
    snapshot!(settings["embedders"]["manual"], @r#"{"source":"userProvided","dimensions":3,"binaryQuantized":false,"quantization":"scalar","oversampling":4.0}"#);
}

#[actix_rt::test]
async fn try_to_leave_the_binary_quantization() {
    let server = Server::new_shared();
    let index = server.unique_index();

    set_embedder(server, &index, json!({ "binaryQuantized": true })).await.succeeded();

    let ret = set_embedder(server, &index, json!({ "quantization": "scalar" })).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.quantization`: Cannot change the quantization from `binary` to `scalar`.\n - Note: Quantization is a lossy operation that cannot be reverted.\n - Hint: Add a new embedder with the quantization you want and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);

    let ret = set_embedder(server, &index, json!({ "quantization": "none" })).await;
    snapshot!(json_string!(ret["error"]), @r#"
    {
      "message": "Index `[uuid]`: `.embedders.manual.binaryQuantized`: Cannot disable the binary quantization.\n - Note: Binary quantization is a lossy operation that cannot be reverted.\n - Hint: Add a new embedder that is non-quantized and regenerate the vectors.",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);
}

#[actix_rt::test]
async fn oversampling_must_be_in_range() {
    let server = Server::new_shared();
    let index = server.unique_index();

    let mut messages = Vec::new();
    for oversampling in [json!(0.5), json!(101), json!("three")] {
        let (response, code) = index
            .update_settings(json!({
              "embedders": {
                  "manual": {
                      "source": "userProvided",
                      "dimensions": 3,
                      "oversampling": oversampling,
                  }
              },
            }))
            .await;
        snapshot!(code, @"400 Bad Request");
        snapshot!(response["code"], @r#""invalid_settings_embedders""#);
        messages.push(response["message"].clone());
    }
    snapshot!(json_string!(messages), @r#"
    [
      "Invalid value at `.embedders.manual.oversampling`: the oversampling must be in the range [1, 100], got 0.5",
      "Invalid value at `.embedders.manual.oversampling`: the oversampling must be in the range [1, 100], got 101",
      "Invalid value type at `.embedders.manual.oversampling`: expected a number, but found a string: `\"three\"`"
    ]
    "#);

    let (response, code) = index
        .update_settings(json!({
          "embedders": {
              "manual": { "source": "userProvided", "dimensions": 3, "quantization": "product" }
          },
        }))
        .await;
    snapshot!(code, @"400 Bad Request");
    snapshot!(json_string!(response), @r#"
    {
      "message": "Unknown value `product` at `.embedders.manual.quantization`: expected one of `none`, `binary`, `scalar`",
      "code": "invalid_settings_embedders",
      "type": "invalid_request",
      "link": "https://docs.meilisearch.com/errors#invalid_settings_embedders"
    }
    "#);
}
