use std::collections::HashSet;

use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng};

use crate::distance::{AsymmetricDistance, Cosine, Hamming};
use crate::internals::UnalignedVector;
use crate::node::Item;
use crate::ordered_float::OrderedFloat;
use crate::tests::{DatabaseHandle, create_database};
use crate::{Distance, ItemId, Reader, Writer};

const M: usize = 16;
const M0: usize = 32;

fn random_vectors(n: usize, dimensions: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..n).map(|_| (0..dimensions).map(|_| rng.random_range(-1.0..1.0)).collect()).collect()
}

fn item<D: Distance>(vector: &[f32]) -> Item<'_, D> {
    let vector = UnalignedVector::from_slice(vector);
    Item { header: D::new_header(&vector), vector }
}

fn asymmetric(query: &[f32], stored: &[f32]) -> f32 {
    Hamming::asymmetric_distance(&Hamming::prepare_query(query), &item::<Hamming>(stored))
}

/// The `k` nearest items to `query` by exact cosine distance, over all `vectors`.
fn exact_top_k(vectors: &[Vec<f32>], query: &[f32], k: usize) -> Vec<ItemId> {
    let query = item::<Cosine>(query);
    let mut all: Vec<_> = vectors
        .iter()
        .enumerate()
        .map(|(id, v)| (id as ItemId, Cosine::distance(&query, &item::<Cosine>(v))))
        .collect();
    all.sort_unstable_by_key(|&(_, d)| OrderedFloat(d));
    all.into_iter().take(k).map(|(id, _)| id).collect()
}

/// The share of `expected` that is in `found`.
fn recall(found: &[(ItemId, f32)], expected: &[ItemId]) -> f32 {
    let found: HashSet<_> = found.iter().map(|(id, _)| id).collect();
    expected.iter().filter(|id| found.contains(id)).count() as f32 / expected.len() as f32
}

fn hamming_database(vectors: &[Vec<f32>], seed: u64) -> DatabaseHandle<Hamming> {
    let handle = create_database::<Hamming>();
    let mut wtxn = handle.env.write_txn().unwrap();
    let writer = Writer::new(handle.database, 0, vectors[0].len());
    for (id, vector) in vectors.iter().enumerate() {
        writer.add_item(&mut wtxn, id as ItemId, vector).unwrap();
    }
    writer.builder(&mut StdRng::seed_from_u64(seed)).build::<M, M0>(&mut wtxn).unwrap();
    wtxn.commit().unwrap();
    handle
}

#[test]
fn a_query_of_signs_gets_the_hamming_distance() {
    // 70 and 3 dimensions do not fill the last stored word.
    for dimensions in [64, 70, 3, 128] {
        let vectors = random_vectors(20, dimensions, dimensions as u64);
        for pair in vectors.chunks_exact(2) {
            let signs: Vec<f32> =
                pair[0].iter().map(|v| if *v > 0.0 { 1.0 } else { -1.0 }).collect();
            let hamming = Hamming::distance(&item(&signs), &item(&pair[1]));
            let asymmetric = asymmetric(&signs, &pair[1]);
            assert!((hamming - asymmetric).abs() < 1e-5, "{hamming} vs {asymmetric}");
        }
    }
}

#[test]
fn the_distance_is_the_cosine_to_the_signs_on_the_hamming_scale() {
    let vectors = random_vectors(40, 100, 7);
    for pair in vectors.chunks_exact(2) {
        let signs: Vec<f32> = pair[1].iter().map(|v| if *v > 0.0 { 1.0 } else { -1.0 }).collect();
        // 100 dimensions are stored in 128 bits.
        let cosine = Cosine::distance(&item(&pair[0]), &item(&signs)) * 100.0 / 128.0;
        let asymmetric = asymmetric(&pair[0], &pair[1]);
        assert!((cosine - asymmetric).abs() < 1e-5, "{cosine} vs {asymmetric}");
    }
    // The length of the query does not change the distance.
    let scaled: Vec<f32> = vectors[0].iter().map(|v| v * 1000.0).collect();
    assert!((asymmetric(&vectors[0], &vectors[1]) - asymmetric(&scaled, &vectors[1])).abs() < 1e-5);
}

#[test]
fn a_zero_query_is_at_the_same_distance_of_every_item() {
    let vectors = random_vectors(4, 70, 8);
    let zero = vec![0.0; 70];
    for vector in &vectors {
        assert_eq!(asymmetric(&zero, vector), 0.5 * 70.0 / 128.0);
    }
}

#[test]
fn asymmetric_search_finds_more_exact_neighbours() {
    const K: usize = 10;
    let vectors = random_vectors(2000, 128, 9);
    let handle = hamming_database(&vectors, 9);
    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();

    let queries = random_vectors(50, 128, 10);
    let (mut symmetric, mut asymmetric) = (0.0, 0.0);
    for query in &queries {
        let expected = exact_top_k(&vectors, query, K);
        let mut searcher = reader.nns(K);
        searcher.ef_search(100);
        symmetric += recall(&searcher.by_vector(&rtxn, query).unwrap().into_nns(), &expected);
        let found = searcher.by_vector_asymmetric(&rtxn, query).unwrap().into_nns();
        assert!(found.is_sorted_by_key(|&(_, d)| OrderedFloat(d)));
        asymmetric += recall(&found, &expected);
    }
    assert!(asymmetric > symmetric, "asymmetric {asymmetric}, symmetric {symmetric}");
}

#[test]
fn asymmetric_search_with_few_candidates_scans_them() {
    let vectors = random_vectors(200, 70, 11);
    let handle = hamming_database(&vectors, 11);
    let rtxn = handle.env.read_txn().unwrap();
    let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();

    let candidates: roaring::RoaringBitmap = (0..200).step_by(7).collect();
    let query = &random_vectors(1, 70, 12)[0];
    let mut searcher = reader.nns(5);
    searcher.candidates(&candidates);
    let found = searcher.by_vector_asymmetric(&rtxn, query).unwrap().into_nns();

    let mut expected: Vec<_> =
        candidates.iter().map(|id| (id, asymmetric(query, &vectors[id as usize]))).collect();
    expected.sort_unstable_by_key(|&(_, d)| OrderedFloat(d));
    expected.truncate(5);
    assert_eq!(found, expected);

    let wrong_dimensions = searcher.by_vector_asymmetric(&rtxn, &query[..10]);
    assert!(wrong_dimensions.is_err());
}

/// Prints, for binary vectors searched with a quantized query (Hamming) and
/// with a full-precision query (asymmetric): recall@10, the share of the 10
/// exact neighbours among the 30 first results (what rescoring with an
/// oversampling of 3 can reach), and the time per query. Run with
/// `cargo test --release -p hannoy measure_asymmetric_recall -- --ignored --nocapture`.
///
/// The vectors are drawn from a mixture of Gaussian clusters, which is closer to
/// text embeddings than uniform noise.
#[test]
#[ignore]
fn measure_asymmetric_recall() {
    const N: usize = 20_000;
    const QUERIES: usize = 200;
    const K: usize = 10;

    for dimensions in [256, 768] {
        let mut rng = StdRng::seed_from_u64(42);
        let centers: Vec<Vec<f32>> = (0..64)
            .map(|_| (0..dimensions).map(|_| rng.random_range(-1.0..1.0)).collect())
            .collect();
        let mut sample = |rng: &mut StdRng| -> Vec<f32> {
            let center = &centers[rng.random_range(0..centers.len())];
            center.iter().map(|c| c + rng.random_range(-0.6..0.6)).collect()
        };
        let vectors: Vec<Vec<f32>> = (0..N).map(|_| sample(&mut rng)).collect();
        let queries: Vec<Vec<f32>> = (0..QUERIES).map(|_| sample(&mut rng)).collect();
        let expected: Vec<_> = queries.iter().map(|q| exact_top_k(&vectors, q, K)).collect();

        let handle = hamming_database(&vectors, 42);
        let rtxn = handle.env.read_txn().unwrap();
        let reader = Reader::<Hamming>::open(&rtxn, 0, handle.database).unwrap();
        println!("N={N} D={dimensions} queries={QUERIES} ef=100");

        for is_asymmetric in [false, true] {
            let (mut at_k, mut at_3k) = (0.0, 0.0);
            let start = std::time::Instant::now();
            for (query, expected) in queries.iter().zip(&expected) {
                let mut searcher = reader.nns(3 * K);
                searcher.ef_search(100);
                let found = if is_asymmetric {
                    searcher.by_vector_asymmetric(&rtxn, query).unwrap().into_nns()
                } else {
                    searcher.by_vector(&rtxn, query).unwrap().into_nns()
                };
                at_k += recall(&found[..K], expected);
                at_3k += recall(&found, expected);
            }
            let per_query = start.elapsed() / QUERIES as u32;
            let name = if is_asymmetric { "asymmetric" } else { "hamming" };
            println!(
                "{name}: recall@{K} {:.3}, exact top {K} in the first {} {:.3}, {per_query:?}/query",
                at_k / QUERIES as f32,
                3 * K,
                at_3k / QUERIES as f32,
            );
        }
    }
}
