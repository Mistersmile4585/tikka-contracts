//! Fuzz target: winner-selection algorithm (issue #445)
//!
//! This harness exercises the pure winner-selection logic used by
//! `finalize_raffle` — specifically the bias-free **rejection-sampling** loop
//! together with the **uniqueness** resample loop that guarantees no ticket is
//! drawn twice. It mirrors the algorithms in
//! `contracts/raffle-instance/src/randomness.rs`
//! (`OracleSeedWinnerSelection::select_winner_indices` rejection sampling and
//! `PrngWinnerSelection::select_winner_indices` deduplication) without any
//! Soroban host calls so it can run under `cargo fuzz` and `cargo test`.
//!
//! Invariants that must never be violated, for any seed / ticket / winner-count
//! combination (see issue #445):
//!   1. TERMINATION — selection always returns; it never hangs or loops forever.
//!   2. CORRECT COUNT — exactly `min(winner_count, total_tickets)` indices.
//!   3. VALID RANGE — every index is in `[0, total_tickets)`.
//!   4. UNIQUENESS — no index appears more than once.
//!   5. DETERMINISM — same inputs always produce the same winners.
//!
//! Run for 5 minutes (Linux/WSL with nightly):
//!   cargo fuzz run fuzz_winner_selection -- -max_total_time=300

#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

// ───────────────────────────── Input types ──────────────────────────────────

#[derive(Debug, Arbitrary)]
struct SelectionInput {
    /// Externally-provided / PRNG-derived seed driving the draw.
    seed: u64,
    /// Total tickets sold. Constrained to 1..=256 in the harness to keep runs
    /// fast while still covering the small-pool edge cases that stress the
    /// rejection-sampling and uniqueness loops the hardest.
    tickets_raw: u8,
    /// Requested winner count. Clamped to 1..=tickets_sold so the uniqueness
    /// loop always has enough distinct indices to satisfy the request.
    winners_raw: u8,
}

// ─────────────────────── Pure-logic extraction ──────────────────────────────

/// LCG step shared by both contract paths (constants from Knuth's MMIX).
#[inline]
fn advance(seed: u64) -> u64 {
    seed.wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407)
}

/// Pure model of `finalize_raffle` winner selection.
///
/// Combines the two properties the on-chain code guarantees:
///   * **Bias-free** sampling via rejection of the high `u64` tail (mirrors
///     `OracleSeedWinnerSelection`).
///   * **Uniqueness** via resample-on-collision (mirrors the dedup loop in
///     `PrngWinnerSelection`).
///
/// `winner_count` is clamped to `total_tickets`, exactly as the real PRNG path
/// does with `winner_count.min(total_tickets)`, so the uniqueness loop can
/// always terminate.
fn select_winner_indices_pure(seed: u64, total_tickets: u32, winner_count: u32) -> Vec<u32> {
    let mut indices: Vec<u32> = Vec::new();
    if total_tickets == 0 || winner_count == 0 {
        return indices;
    }

    let n = total_tickets as u64;
    // Largest multiple of n that fits in u64 — samples at/above this are in the
    // biased tail and get rejected.
    let largest_multiple = (u64::MAX / n) * n;

    let effective_count = winner_count.min(total_tickets);
    let mut current_seed = seed;

    while (indices.len() as u32) < effective_count {
        // Rejection sampling: advance until the sample is bias-free.
        let idx = loop {
            if current_seed < largest_multiple {
                let candidate = (current_seed % n) as u32;
                // Advance the seed for the next draw regardless of acceptance.
                current_seed = advance(current_seed);
                break candidate;
            }
            current_seed = advance(current_seed);
        };

        // Uniqueness: skip indices already chosen.
        if !indices.contains(&idx) {
            indices.push(idx);
        }
    }

    indices
}

// ─────────────────────────── Fuzz entry point ───────────────────────────────

fuzz_target!(|input: SelectionInput| {
    // Constrain to valid, fast-to-draw ranges.
    let total_tickets = input.tickets_raw as u32 + 1; // 1..=256
    let winner_count = (input.winners_raw as u32 % total_tickets) + 1; // 1..=total_tickets

    let winners = select_winner_indices_pure(input.seed, total_tickets, winner_count);

    // INVARIANT 2: correct count.
    let expected = winner_count.min(total_tickets);
    assert_eq!(
        winners.len() as u32,
        expected,
        "winner count mismatch: got {} want {expected} (tickets={total_tickets}, requested={winner_count})",
        winners.len()
    );

    for (pos, &idx) in winners.iter().enumerate() {
        // INVARIANT 3: valid range.
        assert!(
            idx < total_tickets,
            "winner index {idx} >= total_tickets {total_tickets}"
        );
        // INVARIANT 4: uniqueness.
        assert!(
            !winners[..pos].contains(&idx),
            "duplicate winner index {idx} at position {pos}"
        );
    }

    // INVARIANT 5: determinism.
    let again = select_winner_indices_pure(input.seed, total_tickets, winner_count);
    assert_eq!(winners, again, "non-deterministic winner selection");
});

// ───────────────────── Smoke tests (cargo test -p raffle-fuzz) ─────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_ticket_single_winner() {
        let w = select_winner_indices_pure(123, 1, 1);
        assert_eq!(w, vec![0]);
    }

    #[test]
    fn zero_tickets_returns_empty() {
        assert!(select_winner_indices_pure(123, 0, 5).is_empty());
    }

    #[test]
    fn zero_winners_returns_empty() {
        assert!(select_winner_indices_pure(123, 10, 0).is_empty());
    }

    #[test]
    fn winner_count_clamped_to_tickets() {
        // Requesting more winners than tickets yields a full, unique sweep.
        let w = select_winner_indices_pure(0xDEAD_BEEF, 5, 100);
        assert_eq!(w.len(), 5);
        for i in 0..5u32 {
            assert!(w.contains(&i), "missing index {i} in full sweep");
        }
    }

    #[test]
    fn all_indices_in_range_and_unique() {
        let cases: &[(u64, u32, u32)] = &[
            (0, 1, 1),
            (u64::MAX, 255, 255),
            (12345, 100, 50),
            (0xFFFF_0000_FFFF_0000, 7, 7),
            (1, 2, 2),
        ];
        for &(seed, total, want) in cases {
            let w = select_winner_indices_pure(seed, total, want);
            assert_eq!(w.len() as u32, want.min(total));
            for (pos, &idx) in w.iter().enumerate() {
                assert!(idx < total, "idx {idx} out of range for total {total}");
                assert!(!w[..pos].contains(&idx), "duplicate {idx}");
            }
        }
    }

    #[test]
    fn deterministic_for_same_inputs() {
        let a = select_winner_indices_pure(42, 200, 17);
        let b = select_winner_indices_pure(42, 200, 17);
        assert_eq!(a, b);
    }

    #[test]
    fn full_sweep_is_a_permutation() {
        // Selecting every ticket must produce a permutation of 0..total.
        let total = 64;
        let mut w = select_winner_indices_pure(0x1234_5678_9ABC_DEF0, total, total);
        assert_eq!(w.len() as u32, total);
        w.sort_unstable();
        for (i, &idx) in w.iter().enumerate() {
            assert_eq!(idx, i as u32, "not a permutation at position {i}");
        }
    }

    #[test]
    fn terminates_on_pathological_seed_near_rejection_boundary() {
        // A seed just below u64::MAX exercises the rejection-sampling tail.
        let w = select_winner_indices_pure(u64::MAX - 1, 3, 3);
        assert_eq!(w.len(), 3);
    }
}
