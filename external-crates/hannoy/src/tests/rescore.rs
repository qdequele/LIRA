use std::collections::HashSet;

use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng};

use crate::distance::{Cosine, Hamming};
use crate::internals::UnalignedVector;
use crate::node::Item;
use crate::ordered_float::OrderedFloat;
use crate::tests::{DatabaseHandle, create_database, rng};
use crate::{Distance, ItemId, Reader, Writer};

const M: usize = 16;
const M0: usize = 32;
const DIM: usize = 64;

fn random_vectors(n: usize, seed: u64) -> Vec<[f32; DIM]> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..n).map(|_| std::array::from_fn(|_| rng.random_range(-1.0..1.0))).collect()
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f32 {
    let a = UnalignedVector::from_slice(a);
    let a = Item::<Cosine> { header: Cosine::new_header(&a), vector: a };
    let b = UnalignedVector::from_slice(b);
    let b = Item::<Cosine> { header: Cosine::new_header(&b), vector: b };
    Cosine::distance(&a, &b)
}

/// The `k` nearest items to `query` by exact cosine distance, over all `vectors`.
fn exact_top_k(vectors: &[[f32; DIM]], query: &[f32], k: usize) -> Vec<ItemId> {
    let mut all: Vec<_> = vectors
        .iter()
        .enumerate()
        .map(|(id, v)| (id as ItemId, cosine_distance(query, v)))
        .collect();
    all.sort_unstable_by_key(|&(_, d)| OrderedFloat(d));
    all.into_iter().take(k).map(|(id, _)| id).collect()
}

fn recall(found: &[(ItemId, f32)], expected: &[ItemId]) -> f32 {
    let expected: HashSet<_> = expected.iter().collect();
    found.iter().filter(|(id, _)| expected.contains(id)).count() as f32 / expected.len() as f32
}

fn quantized_database_with_originals(vectors: &[[f32; DIM]]) -> DatabaseHandle<Hamming> {
    let handle = create_database::<Hamming>();
    let mut wtxn = handle.env.write_txn().unwrap();
    let mut writer = Writer::new(handle.database, 0, DIM);
    writer.store_originals(true);
    for (id, vector) in vectors.iter().enumerate() {
        writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
    }
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();
    handle
}

#[test]
fn rescore_orders_candidates_by_exact_distance() {
    let vectors = random_vectors(500, 1);
    let handle = quantized_database_with_originals(&vectors);
    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();

    let query = random_vectors(1, 2)[0];
    let candidates = reader.nns(30).by_vector(&rtxn, &query).unwrap().into_nns();
    let rescored = reader.rescore::<Cosine>(&rtxn, &query, &candidates).unwrap().unwrap();

    assert_eq!(rescored.len(), candidates.len());
    for window in rescored.windows(2) {
        assert!(window[0].1 <= window[1].1, "not sorted: {window:?}");
    }
    for &(id, distance) in &rescored {
        assert_eq!(distance, cosine_distance(&query, &vectors[id as usize]));
    }
}

#[test]
fn rescoring_an_oversampled_search_improves_recall() {
    const K: usize = 10;
    const OVERSAMPLING: usize = 3;
    let vectors = random_vectors(2000, 3);
    let handle = quantized_database_with_originals(&vectors);
    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();

    let (mut plain, mut rescored) = (0.0, 0.0);
    let queries = random_vectors(50, 4);
    for query in &queries {
        let expected = exact_top_k(&vectors, query, K);

        let mut searcher = reader.nns(K);
        searcher.ef_search(100);
        plain += recall(&searcher.by_vector(&rtxn, query).unwrap().into_nns(), &expected);

        let mut searcher = reader.nns(K * OVERSAMPLING);
        searcher.ef_search(100);
        let candidates = searcher.by_vector(&rtxn, query).unwrap().into_nns();
        let mut top = reader.rescore::<Cosine>(&rtxn, query, &candidates).unwrap().unwrap();
        top.truncate(K);
        rescored += recall(&top, &expected);
    }
    let (plain, rescored) = (plain / queries.len() as f32, rescored / queries.len() as f32);

    assert!(rescored > plain, "recall@{K}: quantized {plain}, rescored {rescored}");
}

#[test]
fn rescore_needs_every_original() {
    let vectors = random_vectors(50, 5);
    let handle = create_database::<Hamming>();
    let mut wtxn = handle.env.write_txn().unwrap();
    let mut writer = Writer::new(handle.database, 0, DIM);
    for (id, vector) in vectors.iter().enumerate() {
        // Only the even items keep their original.
        writer.store_originals(id % 2 == 0);
        writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
    }
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();

    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();
    assert_eq!(reader.item_original_vector(&rtxn, 0).unwrap().as_deref(), Some(&vectors[0][..]));
    assert_eq!(reader.item_original_vector(&rtxn, 1).unwrap(), None);

    let even = [(0, 0.0), (2, 0.0)];
    assert!(reader.rescore::<Cosine>(&rtxn, &vectors[0], &even).unwrap().is_some());
    let mixed = [(0, 0.0), (1, 0.0)];
    assert!(reader.rescore::<Cosine>(&rtxn, &vectors[0], &mixed).unwrap().is_none());
}

#[test]
fn deleting_an_item_deletes_its_original() {
    let vectors = random_vectors(20, 6);
    let handle = quantized_database_with_originals(&vectors);
    let mut wtxn = handle.env.write_txn().unwrap();
    let writer = Writer::<Hamming>::new(handle.database, 0, DIM);
    assert!(writer.del_item(&mut wtxn, 3).unwrap());
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();

    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();
    assert_eq!(reader.item_original_vector(&rtxn, 3).unwrap(), None);
    assert!(reader.item_original_vector(&rtxn, 4).unwrap().is_some());
    reader.assert_validity(&rtxn).unwrap();
}

#[test]
fn quantizing_keeps_the_full_precision_vectors() {
    let vectors = random_vectors(100, 7);
    let handle = create_database::<Cosine>();
    let mut wtxn = handle.env.write_txn().unwrap();
    let writer = Writer::new(handle.database, 0, DIM);
    for (id, vector) in vectors.iter().enumerate() {
        writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
    }
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();

    let mut wtxn = handle.env.write_txn().unwrap();
    let mut writer = Writer::<Cosine>::new(handle.database, 0, DIM);
    writer.store_originals(true);
    let writer = writer.prepare_changing_distance::<Hamming>(&mut wtxn).unwrap();
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();

    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database.remap_data_type()).unwrap();
    for (id, vector) in vectors.iter().enumerate() {
        let original = reader.item_original_vector(&rtxn, id as ItemId).unwrap();
        assert_eq!(original.as_deref(), Some(&vector[..]));
    }
    reader.assert_validity(&rtxn).unwrap();
}

/// Prints recall@10 of a binary-quantized (Hamming) index, without and with
/// rescoring, for a few oversampling factors. Run with
/// `cargo test --release -p hannoy measure_rescoring_recall -- --ignored --nocapture`.
///
/// The vectors are drawn from a mixture of Gaussian clusters, which is closer to
/// text embeddings than uniform noise.
#[test]
#[ignore]
fn measure_rescoring_recall() {
    const N: usize = 20_000;
    const QUERIES: usize = 200;
    const K: usize = 10;
    const D: usize = 256;

    let mut rng = StdRng::seed_from_u64(42);
    let centers: Vec<[f32; D]> =
        (0..64).map(|_| std::array::from_fn(|_| rng.random_range(-1.0..1.0))).collect();
    let mut sample = |rng: &mut StdRng| -> [f32; D] {
        let center = &centers[rng.random_range(0..centers.len())];
        std::array::from_fn(|i| center[i] + rng.random_range(-0.6..0.6))
    };
    let vectors: Vec<[f32; D]> = (0..N).map(|_| sample(&mut rng)).collect();
    let queries: Vec<[f32; D]> = (0..QUERIES).map(|_| sample(&mut rng)).collect();

    let handle = create_database::<Hamming>();
    let mut wtxn = handle.env.write_txn().unwrap();
    let mut writer = Writer::new(handle.database, 0, D);
    writer.store_originals(true);
    for (id, vector) in vectors.iter().enumerate() {
        writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
    }
    writer.builder(&mut rng).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();

    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();
    let expected: Vec<Vec<ItemId>> = queries
        .iter()
        .map(|q| {
            let mut all: Vec<_> = vectors
                .iter()
                .enumerate()
                .map(|(id, v)| (id as ItemId, cosine_distance(q, v)))
                .collect();
            all.sort_unstable_by_key(|&(_, d)| OrderedFloat(d));
            all.into_iter().take(K).map(|(id, _)| id).collect()
        })
        .collect();

    println!("N={N} D={D} queries={QUERIES} recall@{K}, ef=max(10*fetched, 100)");
    for oversampling in [1, 2, 3, 4, 8] {
        let fetched = K * oversampling;
        let (mut plain, mut rescored) = (0.0, 0.0);
        let start = std::time::Instant::now();
        for (query, expected) in queries.iter().zip(&expected) {
            let mut searcher = reader.nns(fetched);
            searcher.ef_search((fetched * 10).max(100));
            let candidates = searcher.by_vector(&rtxn, query).unwrap().into_nns();
            plain += recall(&candidates[..K.min(candidates.len())], expected);
            let mut top = reader.rescore::<Cosine>(&rtxn, query, &candidates).unwrap().unwrap();
            top.truncate(K);
            rescored += recall(&top, expected);
        }
        let per_query = start.elapsed() / QUERIES as u32;
        println!(
            "oversampling {oversampling}x: quantized {:.3}, rescored {:.3}, {per_query:?}/query",
            plain / QUERIES as f32,
            rescored / QUERIES as f32,
        );
    }
}
