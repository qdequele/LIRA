use std::collections::HashSet;

use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng};

use crate::distance::{Cosine, ScalarQuantizedCosine};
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

fn distance<D: Distance>(a: &[f32], b: &[f32]) -> f32 {
    let a = UnalignedVector::from_slice(a);
    let a = Item::<D> { header: D::new_header(&a), vector: a };
    let b = UnalignedVector::from_slice(b);
    let b = Item::<D> { header: D::new_header(&b), vector: b };
    D::distance(&a, &b)
}

/// The `k` nearest items to `query` by exact cosine distance, over all `vectors`.
fn exact_top_k(vectors: &[[f32; DIM]], query: &[f32], k: usize) -> Vec<ItemId> {
    let mut all: Vec<_> = vectors
        .iter()
        .enumerate()
        .map(|(id, v)| (id as ItemId, distance::<Cosine>(query, v)))
        .collect();
    all.sort_unstable_by_key(|&(_, d)| OrderedFloat(d));
    all.into_iter().take(k).map(|(id, _)| id).collect()
}

fn recall(found: &[(ItemId, f32)], expected: &[ItemId]) -> f32 {
    let expected: HashSet<_> = expected.iter().collect();
    found.iter().filter(|(id, _)| expected.contains(id)).count() as f32 / expected.len() as f32
}

fn scalar_database(vectors: &[[f32; DIM]]) -> DatabaseHandle<ScalarQuantizedCosine> {
    let handle = create_database::<ScalarQuantizedCosine>();
    let mut wtxn = handle.env.write_txn().unwrap();
    let writer = Writer::new(handle.database, 0, DIM);
    for (id, vector) in vectors.iter().enumerate() {
        writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
    }
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();
    handle
}

#[test]
fn quantized_distance_is_close_to_the_cosine() {
    let vectors = random_vectors(200, 1);
    for pair in vectors.chunks_exact(2) {
        let exact = distance::<Cosine>(&pair[0], &pair[1]);
        let quantized = distance::<ScalarQuantizedCosine>(&pair[0], &pair[1]);
        assert!((exact - quantized).abs() < 0.005, "cosine {exact}, quantized {quantized}");
    }
    // The scale of a vector does not change its distance to another one.
    let scaled = vectors[0].map(|value| value * 1000.0);
    assert_eq!(
        distance::<ScalarQuantizedCosine>(&vectors[0], &vectors[1]),
        distance::<ScalarQuantizedCosine>(&scaled, &vectors[1]),
    );
    assert_eq!(distance::<ScalarQuantizedCosine>(&vectors[0], &vectors[0]), 0.0);
}

#[test]
fn search_finds_the_exact_neighbours() {
    const K: usize = 10;
    let vectors = random_vectors(2000, 2);
    let handle = scalar_database(&vectors);
    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<ScalarQuantizedCosine>::open(&rtxn, 0, handle.database).unwrap();
    reader.assert_validity(&rtxn).unwrap();

    let queries = random_vectors(50, 3);
    let mut total = 0.0;
    for query in &queries {
        let mut searcher = reader.nns(K);
        searcher.ef_search(100);
        let found = searcher.by_vector(&rtxn, query).unwrap().into_nns();
        total += recall(&found, &exact_top_k(&vectors, query, K));
    }
    let recall = total / queries.len() as f32;
    assert!(recall > 0.85, "recall@{K}: {recall}");
}

#[test]
fn stored_vectors_are_read_back_approximately() {
    let vectors = random_vectors(10, 4);
    let handle = scalar_database(&vectors);
    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<ScalarQuantizedCosine>::open(&rtxn, 0, handle.database).unwrap();

    for (id, vector) in vectors.iter().enumerate() {
        let read = reader.item_vector(&rtxn, id as ItemId).unwrap().unwrap();
        assert_eq!(read.len(), DIM);
        for (read, original) in read.iter().zip(vector) {
            // Half a quantization level of a vector whose largest magnitude is below 1.
            assert!((read - original).abs() <= 0.5 / 127.0 + f32::EPSILON);
        }
    }
}

#[test]
fn quantizing_keeps_the_full_precision_vectors() {
    let vectors = random_vectors(100, 5);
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
    let writer = writer.prepare_changing_distance::<ScalarQuantizedCosine>(&mut wtxn).unwrap();
    writer.builder(&mut rng()).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();

    let rtxn = handle.env.read_txn().unwrap();
    let reader =
        Reader::<ScalarQuantizedCosine>::open(&rtxn, 0, handle.database.remap_data_type()).unwrap();
    reader.assert_validity(&rtxn).unwrap();
    for (id, vector) in vectors.iter().enumerate() {
        let original = reader.item_original_vector(&rtxn, id as ItemId).unwrap();
        assert_eq!(original.as_deref(), Some(&vector[..]));
    }

    let query = random_vectors(1, 6)[0];
    let candidates = reader.nns(30).by_vector(&rtxn, &query).unwrap().into_nns();
    let rescored = reader.rescore::<Cosine>(&rtxn, &query, &candidates).unwrap().unwrap();
    for &(id, rescored) in &rescored {
        assert_eq!(rescored, distance::<Cosine>(&query, &vectors[id as usize]));
    }
}

/// Prints recall@10 and the time per query of the same vectors stored as
/// `f32` (Cosine) and as one byte per dimension (ScalarQuantizedCosine). Run with
/// `cargo test --release -p hannoy measure_scalar_recall -- --ignored --nocapture`.
///
/// The vectors are drawn from a mixture of Gaussian clusters, which is closer to
/// text embeddings than uniform noise.
#[test]
#[ignore]
fn measure_scalar_recall() {
    const N: usize = 20_000;
    const QUERIES: usize = 200;
    const K: usize = 10;
    const D: usize = 256;

    fn run<DI: Distance>(vectors: &[[f32; D]], queries: &[[f32; D]], expected: &[Vec<ItemId>]) {
        let handle = create_database::<DI>();
        let mut wtxn = handle.env.write_txn().unwrap();
        let writer = Writer::new(handle.database, 0, D);
        for (id, vector) in vectors.iter().enumerate() {
            writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
        }
        writer.builder(&mut StdRng::seed_from_u64(42)).build::<M, M0>(&mut wtxn).unwrap();
        wtxn.commit().unwrap();

        let rtxn = handle.env.read_txn().unwrap();
        let reader = Reader::<DI>::open(&rtxn, 0, handle.database).unwrap();
        let mut total = 0.0;
        let start = std::time::Instant::now();
        for (query, expected) in queries.iter().zip(expected) {
            let mut searcher = reader.nns(K);
            searcher.ef_search(100);
            total += recall(&searcher.by_vector(&rtxn, query).unwrap().into_nns(), expected);
        }
        let per_query = start.elapsed() / QUERIES as u32;
        println!("{}: recall@{K} {:.3}, {per_query:?}/query", DI::name(), total / QUERIES as f32);
    }

    let mut rng = StdRng::seed_from_u64(42);
    let centers: Vec<[f32; D]> =
        (0..64).map(|_| std::array::from_fn(|_| rng.random_range(-1.0..1.0))).collect();
    let mut sample = |rng: &mut StdRng| -> [f32; D] {
        let center = &centers[rng.random_range(0..centers.len())];
        std::array::from_fn(|i| center[i] + rng.random_range(-0.6..0.6))
    };
    let vectors: Vec<[f32; D]> = (0..N).map(|_| sample(&mut rng)).collect();
    let queries: Vec<[f32; D]> = (0..QUERIES).map(|_| sample(&mut rng)).collect();
    let expected: Vec<Vec<ItemId>> = queries
        .iter()
        .map(|query| {
            let cosine = |v: &[f32; D]| {
                let (q, v) = (UnalignedVector::from_slice(query), UnalignedVector::from_slice(v));
                let q = Item::<Cosine> { header: Cosine::new_header(&q), vector: q };
                let v = Item::<Cosine> { header: Cosine::new_header(&v), vector: v };
                Cosine::distance(&q, &v)
            };
            let mut all: Vec<_> =
                vectors.iter().enumerate().map(|(id, v)| (id as ItemId, cosine(v))).collect();
            all.sort_unstable_by_key(|&(_, d)| OrderedFloat(d));
            all.into_iter().take(K).map(|(id, _)| id).collect()
        })
        .collect();

    println!("N={N} D={D} queries={QUERIES} ef=100");
    run::<Cosine>(&vectors, &queries, &expected);
    run::<ScalarQuantizedCosine>(&vectors, &queries, &expected);
}
