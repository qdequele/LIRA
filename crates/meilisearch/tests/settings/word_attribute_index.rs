//! `proximityPrecision: none` and `wordAttributeIndex: whenNeeded`, and the searches
//! they refuse.

use meili_snap::{json_string, snapshot};

use crate::common::Server;
use crate::json;

async fn minimal_index(server: &Server<crate::common::Shared>) -> crate::common::index::Index<'_> {
    let index = server.unique_index();
    let (task, _) = index
        .add_documents(
            json!([
                { "id": 1, "title": "red apple pie", "text": "the best pie of the summer" },
                { "id": 2, "title": "apple", "text": "a red pie and a green apple" },
                { "id": 3, "title": "winter", "text": "pie apple red" },
            ]),
            None,
        )
        .await;
    server.wait_task(task.uid()).await.succeeded();
    let (response, code) = index
        .update_settings(json!({
            "proximityPrecision": "none",
            "wordAttributeIndex": "whenNeeded",
            "rankingRules": ["words", "typo"],
        }))
        .await;
    assert_eq!("202", code.as_str(), "{response:?}");
    server.wait_task(response.uid()).await.succeeded();
    index
}

#[actix_rt::test]
async fn settings() {
    let server = Server::new_shared();
    let index = minimal_index(server).await;

    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["proximityPrecision"]), @"\"none\"");
    snapshot!(json_string!(response["wordAttributeIndex"]), @"\"whenNeeded\"");

    let (response, code) =
        index.update_settings(json!({ "wordAttributeIndex": "sometimes" })).await;
    snapshot!(code, @"400 Bad Request");
    snapshot!(json_string!(response), @"{
  \"message\": \"Unknown value `sometimes` at `.wordAttributeIndex`: expected one of `always`, `whenNeeded`\",
  \"code\": \"invalid_settings_word_attribute_index\",
  \"type\": \"invalid_request\",
  \"link\": \"https://docs.meilisearch.com/errors#invalid_settings_word_attribute_index\"
}");

    let url = format!("/indexes/{}/settings/word-attribute-index", index.uid);
    let (response, code) = server.service.put(url, json!("always")).await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["wordAttributeIndex"]), @"null");

    let (response, code) = index.delete_settings().await;
    snapshot!(code, @"202 Accepted");
    server.wait_task(response.uid()).await.succeeded();
    let (response, _) = index.settings().await;
    snapshot!(json_string!(response["proximityPrecision"]), @"\"byWord\"");
    snapshot!(json_string!(response["wordAttributeIndex"]), @"null");
}

#[actix_rt::test]
async fn searches() {
    let server = Server::new_shared();
    let index = minimal_index(server).await;

    index
        .search(json!({ "q": "pie apple", "attributesToRetrieve": ["id"] }), |response, code| {
            snapshot!(code, @"200 OK");
            snapshot!(json_string!(response["hits"]), @"[
  {
    \"id\": 1
  },
  {
    \"id\": 2
  },
  {
    \"id\": 3
  }
]");
        })
        .await;

    // A phrase of one word is a word.
    index
        .search(json!({ "q": "\"apple\"", "attributesToRetrieve": ["id"] }), |response, code| {
            snapshot!(code, @"200 OK");
            snapshot!(json_string!(response["hits"]), @"[
  {
    \"id\": 1
  },
  {
    \"id\": 2
  },
  {
    \"id\": 3
  }
]");
        })
        .await;

    index
        .search(json!({ "q": "\"apple pie\"" }), |response, code| {
            snapshot!(code, @"400 Bad Request");
            snapshot!(json_string!(response), @"{
  \"message\": \"Index `[uuid]`: Phrase search needs the proximity of the words, and this index does not store it: its `proximityPrecision` is `none`. Search the words without quotes, or set `proximityPrecision` to `byWord`, `byAttribute` or `byPosition`.\",
  \"code\": \"invalid_search_q\",
  \"type\": \"invalid_request\",
  \"link\": \"https://docs.meilisearch.com/errors#invalid_search_q\"
}");
        })
        .await;

    index
        .search(json!({ "q": "apple", "attributesToSearchOn": ["title"] }), |response, code| {
            snapshot!(code, @"400 Bad Request");
            snapshot!(json_string!(response), @"{
  \"message\": \"Index `[uuid]`: `attributesToSearchOn` needs the words of each attribute, and this index does not store them: its `wordAttributeIndex` is `whenNeeded` and none of its settings use them. Search all the searchable attributes, or set `wordAttributeIndex` to `always`.\",
  \"code\": \"invalid_search_attributes_to_search_on\",
  \"type\": \"invalid_request\",
  \"link\": \"https://docs.meilisearch.com/errors#invalid_search_attributes_to_search_on\"
}");
        })
        .await;

    // The searchable attributes are `*`: `id`, `title` and `text`. Listing them all is
    // searching all of them.
    index
        .search(
            json!({ "q": "apple", "attributesToSearchOn": ["text", "title", "id"], "attributesToRetrieve": ["id"] }),
            |response, code| {
                snapshot!(code, @"200 OK");
                snapshot!(json_string!(response["hits"]), @"[
  {
    \"id\": 1
  },
  {
    \"id\": 2
  },
  {
    \"id\": 3
  }
]");
            },
        )
        .await;
}

#[actix_rt::test]
async fn implicit_and_explicit_phrases_without_proximity() {
    let server = Server::new_shared();
    let index = minimal_index(server).await;
    let (task, _) = index.update_settings(json!({ "synonyms": { "winter": ["red apple"] } })).await;
    server.wait_task(task.uid()).await.succeeded();

    index
        .search(json!({ "q": "winter", "attributesToRetrieve": ["id"] }), |response, code| {
            snapshot!(code, @"200 OK");
            snapshot!(json_string!(response["hits"]), @"[
  {
    \"id\": 3
  }
]");
        })
        .await;
    index
        .search(json!({ "q": "\"red absentword\"" }), |response, code| {
            snapshot!(code, @"400 Bad Request");
            snapshot!(json_string!(response["code"]), @"\"invalid_search_q\"");
        })
        .await;
}
