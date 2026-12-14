//! Behaviour every backend must share. Run against the in-memory store in unit
//! tests and against Redis/Qdrant/Weaviate when `OGR_TEST_REDIS_ADDR`,
//! `OGR_TEST_QDRANT_URL` or `OGR_TEST_WEAVIATE_URL` are set.

use serde_json::{Map, Value, json};

use super::*;

pub fn props() -> Vec<Property> {
    vec![
        Property {
            name: "response",
            kind: PropertyType::String,
            filterable: false,
        },
        Property {
            name: "stream_chunks",
            kind: PropertyType::StringArray,
            filterable: false,
        },
        Property {
            name: "expires_at",
            kind: PropertyType::Integer,
            filterable: false,
        },
        Property {
            name: "cache_key",
            kind: PropertyType::String,
            filterable: true,
        },
        Property {
            name: "params_hash",
            kind: PropertyType::String,
            filterable: true,
        },
        Property {
            name: "from_ogr_semantic_cache_plugin",
            kind: PropertyType::Boolean,
            filterable: true,
        },
    ]
}

fn entry(key: &str, ph: &str, resp: &str) -> Map<String, Value> {
    json!({
        "response": resp,
        "stream_chunks": ["a", "b"],
        "expires_at": 4102444800i64,
        "cache_key": key,
        "params_hash": ph,
        "from_ogr_semantic_cache_plugin": true,
    })
    .as_object()
    .unwrap()
    .clone()
}

pub async fn run(s: &dyn VectorStore, ns: &str) {
    let _ = s.delete_namespace(ns).await;
    s.create_namespace(ns, 3, &props()).await.unwrap();
    // idempotent
    s.create_namespace(ns, 3, &props()).await.unwrap();
    // dimension mismatch is refused (once something pins the dimension)
    let id1 = uuid_for("one");
    let id2 = uuid_for("two");
    let id3 = uuid_for("three");
    s.add(ns, &id1, Some(&[1.0, 0.0, 0.0]), entry("k1", "p1", "r1"))
        .await
        .unwrap();
    s.add(ns, &id2, Some(&[0.9, 0.1, 0.0]), entry("k1", "p1", "r2"))
        .await
        .unwrap();
    s.add(ns, &id3, Some(&[0.0, 1.0, 0.0]), entry("k2", "p1", "r3"))
        .await
        .unwrap();
    assert!(matches!(
        s.create_namespace(ns, 5, &props()).await,
        Err(VectorStoreError::DimensionMismatch { .. })
    ));

    let got = s.get(ns, &id1).await.unwrap().expect("point read");
    assert_eq!(got.properties["response"], json!("r1"));
    assert_eq!(got.properties["stream_chunks"], json!(["a", "b"]));
    assert_eq!(got.properties["expires_at"].as_i64(), Some(4102444800));
    assert!(s.get(ns, &uuid_for("missing")).await.unwrap().is_none());

    let near = s
        .get_nearest(
            ns,
            &[1.0, 0.0, 0.0],
            &[Query::eq("cache_key", "k1"), Query::eq("params_hash", "p1")],
            0.8,
            5,
        )
        .await
        .unwrap();
    assert_eq!(near.len(), 2, "{near:?}");
    assert_eq!(near[0].id, id1);
    assert!(near[0].score.unwrap() > 0.99);
    assert!(near[1].score.unwrap() < near[0].score.unwrap());

    let none = s
        .get_nearest(
            ns,
            &[0.0, 0.0, 1.0],
            &[Query::eq("cache_key", "k1")],
            0.5,
            5,
        )
        .await
        .unwrap();
    assert!(none.is_empty(), "{none:?}");

    let all = s
        .get_all(ns, &[Query::eq("cache_key", "k1")], 100)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);

    s.delete(ns, &id2).await.unwrap();
    s.delete(ns, &id2).await.unwrap();
    assert!(s.get(ns, &id2).await.unwrap().is_none());

    let n = s
        .delete_all(
            ns,
            &[
                Query::eq("cache_key", "k1"),
                Query::eq("from_ogr_semantic_cache_plugin", true),
            ],
        )
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(s.get(ns, &id1).await.unwrap().is_none());
    assert!(s.get(ns, &id3).await.unwrap().is_some());

    // metadata-only entries (direct-only cache on stores that allow it)
    if !s.requires_vectors() {
        let id4 = uuid_for("four");
        s.add(ns, &id4, None, entry("k3", "p3", "r4"))
            .await
            .unwrap();
        assert_eq!(
            s.get(ns, &id4).await.unwrap().unwrap().properties["response"],
            json!("r4")
        );
    }
    s.delete_namespace(ns).await.unwrap();
}
