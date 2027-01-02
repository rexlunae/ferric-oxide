//! The same-boot A/B comparison of queue policies, and its pass rule.
//!
//! The benchmark measures a policy several times in one boot, alternating with the policy it
//! is compared against, so both see the same runner and the same disk state. Runner hardware
//! varies by about a factor of two between CI jobs, which makes numbers from different runs
//! useless for a gate; rounds in one boot vary by much less, and that variation is the noise
//! the rule allows for.
//!
//! The rule works on *paired* rounds: round `i` of the baseline and round `i` of the candidate
//! run back to back, so their ratio cancels the drift of the runner's speed over the boot,
//! which unpaired medians do not. The candidate passes when the geometric Hodges-Lehmann
//! pseudomedian of the per-round ratios — the median of `sqrt(r_i * r_j)` over all pairs
//! `i <= j`, combining the two middle pairs with `sqrt(a * b)` when the pair count is even —
//! reaches 1 less a tolerance. Under QEMU's `aio=io_uring` backend on shared
//! nested-KVM runners, identical code paths can oscillate between two completion-timing
//! regimes (~30% apart); the plain sample median jumps discontinuously across that gap when
//! half the rounds happen to land on the slow side, whereas pairwise geometric means average
//! across opposite-side pairs while staying ratio-symmetric (`sqrt(r * 1/r) = 1`) and
//! outlier-resistant (breakdown point ~29%). The tolerance is the largest relative spread
//! (largest minus smallest, over the median) of the baseline's rounds, the candidate's rounds
//! and the ratios, clamped to [`MIN_TOLERANCE`]..=[`MAX_TOLERANCE`] permille. The lower clamp
//! allows for noise a few rounds may not show; the upper one keeps a very noisy run from
//! passing a 20% regression.
//!
//! A first batch of [`ROUNDS`] rounds that fails is not yet a verdict ([`Verdict::Confirm`]):
//! the benchmark runs [`CONFIRM_ROUNDS`] more and decides on all of them. Before [`MAX_ROUNDS`]
//! rounds, a batch also asks for confirmation when a majority of its individual per-round
//! ratios fall below `1000 - tolerance`, so a single fast round in the 3-round batch cannot
//! lift the even-pair geometric midpoint past the cutoff and skip confirmation. Two policies
//! that run the same code (`Adaptive` serves inline, as `MainQueue` does, while the scheme
//! serves one call at a time) then pass, because a few unlucky or bimodal rounds no longer
//! dominate the pseudomedian, while a candidate that is really slower is slower in every round
//! and still fails.

/// The smallest tolerance, in permille of the baseline.
pub const MIN_TOLERANCE: u32 = 50;
/// The largest tolerance, in permille of the baseline.
pub const MAX_TOLERANCE: u32 = 175;
/// Rounds in the first batch.
pub const ROUNDS: usize = 3;
/// Rounds added when the first batch fails.
pub const CONFIRM_ROUNDS: usize = 12;
/// The most rounds a comparison uses: the first batch and the confirmation.
pub const MAX_ROUNDS: usize = ROUNDS + CONFIRM_ROUNDS;

/// The most unordered pairs `(i, j)` with `i <= j` in [`MAX_ROUNDS`] rounds.
const MAX_PAIRS: usize = MAX_ROUNDS * (MAX_ROUNDS + 1) / 2;

/// The median of `samples` (the lower middle one for an even count), sorting them in place,
/// or 0 for no samples.
pub fn median(samples: &mut [u32]) -> u32 {
    samples.sort_unstable();
    match samples.len() {
        0 => 0,
        len => samples[(len - 1) / 2],
    }
}

/// How far `samples` spread, largest minus smallest, in permille of their median (0 for no
/// samples or a zero median).
pub fn spread(samples: &mut [u32]) -> u32 {
    let middle = median(samples);
    match (samples.first(), samples.last()) {
        (Some(&low), Some(&high)) if middle > 0 => permille(high - low, middle),
        _ => 0,
    }
}

/// `part` over `whole` in permille, saturating (0 for a zero `whole`).
fn permille(part: u32, whole: u32) -> u32 {
    if whole == 0 {
        return 0;
    }
    u32::try_from(u64::from(part) * 1000 / u64::from(whole)).unwrap_or(u32::MAX)
}

/// Floor of `sqrt(a * b)`. The product of two `u32` values fits in `u64` without overflow,
/// and its integer square root fits back in `u32`.
fn geom_mean(a: u32, b: u32) -> u32 {
    u32::try_from((u64::from(a) * u64::from(b)).isqrt()).unwrap_or(u32::MAX)
}

/// The geometric Hodges-Lehmann pseudomedian of `samples`: the median of
/// `geom_mean(samples[i], samples[j])` over all `i <= j`, or 0 for no samples.
///
/// For an even number of pairs `2k` (including both [`ROUNDS`] = 3 -> 6 pairs and
/// [`MAX_ROUNDS`] = 15 -> 120 pairs), the two middle pairwise means are combined with
/// [`geom_mean`] rather than taking only the lower one. Using the geometric (log-scale)
/// midpoint matches the multiplicative Hodges-Lehmann estimator, keeps the ratio symmetric
/// under swapping baseline and candidate (`ratio(b, c) * ratio(c, b) ≈ 1` up to integer
/// rounding), and avoids downward bias when split completion-timing regimes straddle the
/// middle pair.
///
/// Caller passes at most [`MAX_ROUNDS`] samples.
fn pseudomedian(samples: &[u32]) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    debug_assert!(samples.len() <= MAX_ROUNDS);
    let mut pairs = [0_u32; MAX_PAIRS];
    let mut count = 0;
    for (i, &a) in samples.iter().enumerate() {
        for &b in &samples[i..] {
            pairs[count] = geom_mean(a, b);
            count += 1;
        }
    }
    let pairs = &mut pairs[..count];
    pairs.sort_unstable();
    let mid = count / 2;
    if count.is_multiple_of(2) {
        geom_mean(pairs[mid - 1], pairs[mid])
    } else {
        pairs[mid]
    }
}

/// Round `i`'s ratio, candidate over baseline, in permille. A round whose baseline measured
/// nothing has no ratio to take, so it counts as a tie when the candidate measured nothing too,
/// and as the candidate being as fast as can be when it measured something.
fn round_ratio(baseline: u32, candidate: u32) -> u32 {
    match (baseline, candidate) {
        (0, 0) => 1000,
        (0, _) => u32::MAX,
        (baseline, candidate) => permille(candidate, baseline),
    }
}

/// What to do with a comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// The candidate reaches the baseline within the noise.
    Pass,
    /// The first batch fails: run [`CONFIRM_ROUNDS`] more rounds and compare all of them.
    Confirm,
    /// The candidate is slower than the baseline in [`MAX_ROUNDS`] rounds.
    Fail,
}

/// A candidate policy's rounds against a baseline's, from the same boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comparison {
    /// The baseline's median.
    pub baseline: u32,
    /// The candidate's median.
    pub candidate: u32,
    /// The geometric Hodges-Lehmann pseudomedian of the per-round ratios, candidate over
    /// baseline, in permille (see [`Comparison::new`] for rounds whose baseline measured
    /// nothing).
    pub ratio: u32,
    /// The noise allowed, in permille.
    pub tolerance: u32,
    /// The rounds compared.
    pub rounds: usize,
    /// Whether a preliminary (`rounds < MAX_ROUNDS`) batch had a majority of individual
    /// per-round ratios below `1000 - tolerance`, requiring confirmation before passing.
    confirm_slow_majority: bool,
}

impl Comparison {
    /// Compares `candidate` against `baseline`, where `baseline[i]` and `candidate[i]` were
    /// measured in the same round. Rounds past the shorter slice, and past [`MAX_ROUNDS`], are
    /// left out. A round whose baseline is 0 counts as a tie when its candidate is 0 too, and
    /// as a win for the candidate otherwise, since a zero baseline gives no ratio to take.
    pub fn new(baseline: &[u32], candidate: &[u32]) -> Self {
        let rounds = baseline.len().min(candidate.len()).min(MAX_ROUNDS);
        let mut base = [0; MAX_ROUNDS];
        let mut cand = [0; MAX_ROUNDS];
        let mut ratios = [0; MAX_ROUNDS];
        base[..rounds].copy_from_slice(&baseline[..rounds]);
        cand[..rounds].copy_from_slice(&candidate[..rounds]);
        for ((ratio, &b), &c) in ratios.iter_mut().zip(&base).zip(&cand).take(rounds) {
            *ratio = round_ratio(b, c);
        }
        let (base, cand, ratios) = (
            &mut base[..rounds],
            &mut cand[..rounds],
            &mut ratios[..rounds],
        );
        let tolerance = spread(base)
            .max(spread(cand))
            .max(spread(ratios))
            .clamp(MIN_TOLERANCE, MAX_TOLERANCE);
        let cutoff = 1000 - tolerance;
        let confirm_slow_majority =
            rounds < MAX_ROUNDS && ratios.iter().filter(|&&r| r < cutoff).count() * 2 > rounds;
        Self {
            baseline: median(base),
            candidate: median(cand),
            ratio: pseudomedian(ratios),
            tolerance,
            rounds,
            confirm_slow_majority,
        }
    }

    /// Whether the candidate reaches the baseline within the tolerance.
    ///
    /// Before [`MAX_ROUNDS`] rounds, a batch also does not pass when a majority of its
    /// individual per-round ratios fall below `1000 - self.tolerance`, so one fast round
    /// cannot mask slow rounds and bypass confirmation.
    pub fn passes(&self) -> bool {
        !self.confirm_slow_majority && self.ratio >= 1000 - self.tolerance
    }

    /// What to do next: pass, run the confirmation rounds, or fail.
    pub fn verdict(&self) -> Verdict {
        if self.passes() {
            Verdict::Pass
        } else if self.rounds < MAX_ROUNDS {
            Verdict::Confirm
        } else {
            Verdict::Fail
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_and_spread() {
        assert_eq!(median(&mut []), 0);
        assert_eq!(median(&mut [5]), 5);
        assert_eq!(median(&mut [9, 1, 5]), 5);
        assert_eq!(median(&mut [4, 1, 3, 2]), 2);
        assert_eq!(spread(&mut [900, 1000, 1100]), 200);
        assert_eq!(spread(&mut [0, 0, 0]), 0);
    }

    #[test]
    fn equal_policies_pass() {
        let c = Comparison::new(&[5000, 5100, 4900], &[5050, 4950, 5000]);
        assert_eq!(c.baseline, 5000);
        assert_eq!(c.candidate, 5000);
        // Ratios [1010, 970, 1020] have pairwise geometric means [970, 989, 994, 1010, 1014, 1020];
        // the geometric midpoint of the middle pair (994, 1010) is 1001.
        assert_eq!(c.ratio, 1001);
        assert_eq!(c.verdict(), Verdict::Pass);
    }

    #[test]
    fn pairing_cancels_drift() {
        // The runner slows down over the boot; each round the candidate matches the baseline.
        let c = Comparison::new(&[6000, 5500, 5000], &[5980, 5510, 4990]);
        assert!(c.ratio >= 997);
        assert_eq!(c.verdict(), Verdict::Pass);
    }

    #[test]
    fn identical_code_with_one_bad_round_passes_after_confirmation() {
        // Two of three candidate rounds ~25% slow: three rounds trigger confirmation ...
        let first = Comparison::new(&[6046, 6100, 6000], &[4500, 4550, 6050]);
        assert!(!first.passes());
        assert_eq!(first.verdict(), Verdict::Confirm);
        // ... and CONFIRM_ROUNDS ordinary rounds bring the pseudomedian back to ~1.
        let baseline = [
            6046, 6100, 6000, 6000, 5900, 6100, 5800, 6050, 5950, 6020, 5980, 6010, 5990, 6040,
            5960,
        ];
        let candidate = [
            4500, 4550, 6050, 6010, 5880, 6120, 5790, 6040, 5960, 6030, 5970, 6000, 6010, 6020,
            5980,
        ];
        let all = Comparison::new(&baseline, &candidate);
        assert_eq!(all.rounds, MAX_ROUNDS);
        assert_eq!(all.verdict(), Verdict::Pass);
    }

    #[test]
    fn a_real_regression_still_fails() {
        // A third slower with quiet rounds fails, after the confirmation too.
        let c = Comparison::new(&[6000, 6050, 5950], &[4000, 4020, 3980]);
        assert_eq!(c.tolerance, MIN_TOLERANCE);
        assert_eq!(c.verdict(), Verdict::Confirm);
        let c = Comparison::new(&[6000; MAX_ROUNDS], &[4000; MAX_ROUNDS]);
        assert_eq!(c.verdict(), Verdict::Fail);
        // 20% slower in every round, with rounds noisy enough to reach the cap, fails too.
        let baseline = [
            5000, 6000, 5500, 5200, 5800, 5400, 5600, 5100, 5900, 5300, 5700, 5150, 5850, 5450,
            5550,
        ];
        let candidate = baseline.map(|b| b * 8 / 10);
        let c = Comparison::new(&baseline, &candidate);
        assert_eq!(c.tolerance, MAX_TOLERANCE);
        assert_eq!(c.ratio, 800);
        assert_eq!(c.verdict(), Verdict::Fail);
    }

    #[test]
    fn noise_widens_the_tolerance_up_to_the_cap() {
        // 10% spread in the baseline allows a candidate 8% lower.
        let c = Comparison::new(&[4750, 5000, 5250], &[4600, 4600, 4600]);
        assert_eq!(c.tolerance, 100);
        assert!(c.passes());
        // Wild rounds are capped at MAX_TOLERANCE, so a candidate at half the baseline still fails.
        let c = Comparison::new(&[1000, 5000, 9000], &[500, 2500, 4500]);
        assert_eq!(c.tolerance, MAX_TOLERANCE);
        assert!(!c.passes());
    }

    #[test]
    fn a_faster_candidate_passes() {
        let c = Comparison::new(&[3000, 3000, 3000], &[6000, 6100, 5900]);
        assert!(c.ratio >= 1999);
        assert_eq!(c.verdict(), Verdict::Pass);
    }

    #[test]
    fn edge_cases() {
        // No rounds, unequal lengths and too many rounds do not panic.
        assert_eq!(Comparison::new(&[], &[]).rounds, 0);
        assert_eq!(Comparison::new(&[1, 2, 3], &[1]).rounds, 1);
        assert_eq!(Comparison::new(&[1; 20], &[1; 20]).rounds, MAX_ROUNDS);
    }

    #[test]
    fn zero_baseline_rounds() {
        // All rounds zero on both sides: a tie, which passes.
        let c = Comparison::new(&[0, 0, 0], &[0, 0, 0]);
        assert_eq!(c.ratio, 1000);
        assert_eq!(c.verdict(), Verdict::Pass);
        // A positive candidate against a baseline that measured nothing passes.
        let c = Comparison::new(&[0, 0, 0], &[5, 5, 5]);
        assert_eq!(c.ratio, u32::MAX);
        assert_eq!(c.verdict(), Verdict::Pass);
        // One zero baseline round among ordinary ones does not decide the ratio.
        let c = Comparison::new(&[0, 6000, 6000], &[5900, 5950, 6010]);
        assert_eq!(c.verdict(), Verdict::Pass);
        // Nor do up to four zero-baseline rounds out of MAX_ROUNDS hide a regression.
        let mut baseline = [6000; MAX_ROUNDS];
        baseline[..4].fill(0);
        let c = Comparison::new(&baseline, &[4000; MAX_ROUNDS]);
        assert_eq!(c.ratio, 666);
        assert_eq!(c.verdict(), Verdict::Fail);
        // A zero candidate against a working baseline fails.
        let c = Comparison::new(&[6000; MAX_ROUNDS], &[0; MAX_ROUNDS]);
        assert_eq!(c.verdict(), Verdict::Fail);
    }

    #[test]
    fn bimodal_io_uring_runner_passes_after_confirmation() {
        // Shape of main image CI run 53263110156 (boot (host, none, virtio),
        // iobench-randread-4k-qd1: ab_baseline_iops=13886, ab_candidate_iops=11592, plain median
        // ratio=843): identical code paths oscillating between the fast (~14k IOPS) and slow
        // (~10k IOPS) aio=io_uring regimes, where five of nine paired rounds happen to land with
        // the candidate in the slow regime and four on the same or faster side.
        let baseline = [13750, 13886, 14100, 11400, 9950, 10100, 14400, 14300, 14350];
        let candidate = [11592, 9980, 11592, 13700, 9600, 11850, 11450, 10300, 13300];
        let c = Comparison::new(&baseline, &candidate);
        assert_eq!(c.baseline, 13886);
        assert_eq!(c.candidate, 11592);
        assert!(
            c.passes(),
            "bimodal identical-code sample should pass: {c:?}"
        );
    }

    #[test]
    fn pseudomedian_is_ratio_symmetric_and_resists_outliers() {
        // Exact reciprocal pair (0.75x and 1.333x) averages back to ~1.0 rather than biasing high.
        assert_eq!(geom_mean(750, 1333), 999);
        assert_eq!(geom_mean(u32::MAX, u32::MAX), u32::MAX);
        assert_eq!(pseudomedian(&[750, 1000, 1333]), 999);
        // Three huge positive outliers cannot hide a 30% regression in the other twelve rounds.
        let mut ratios = [700; MAX_ROUNDS];
        ratios[..3].fill(5000);
        assert_eq!(pseudomedian(&ratios), 700);
    }

    #[test]
    fn pseudomedian_uses_geometric_midpoint_for_even_pair_counts() {
        // Odd pair counts keep the single middle element: 1 round -> 1 pair, 2 rounds -> 3 pairs.
        assert_eq!(pseudomedian(&[850]), 850);
        assert_eq!(pseudomedian(&[400, 900]), 600);

        // 3 rounds -> 6 pairs: [680, 812, 812, 970, 970, 970].
        // Middle pair is (812, 970); geometric midpoint is floor(sqrt(812 * 970)) = 887,
        // not the lower element 812.
        assert_eq!(pseudomedian(&[680, 970, 970]), 887);

        // 4 rounds -> 10 pairs: [400, 400, 400, 632, 632, 800, 800, 1000, 1264, 1600].
        // Middle pair is (632, 800); geometric midpoint is floor(sqrt(632 * 800)) = 711.
        assert_eq!(pseudomedian(&[400, 400, 1000, 1600]), 711);

        // 15 rounds (MAX_ROUNDS) -> 120 pairs: 5 at 680, 9 at 970, 1 at 1400.
        // 60 pairs are <= 812 and 60 are >= 970, so the middle pair is (812, 970) -> 887,
        // clearing the 825 permille cutoff (1000 - MAX_TOLERANCE) instead of failing at 812.
        let baseline = [10_000; MAX_ROUNDS];
        let candidate = [
            6800, 9700, 9700, 6800, 6800, 6800, 6800, 9700, 9700, 9700, 9700, 9700, 9700, 9700,
            14_000,
        ];
        let first = Comparison::new(&baseline[..ROUNDS], &candidate[..ROUNDS]);
        assert_eq!(first.ratio, 887);
        assert_eq!(first.verdict(), Verdict::Pass);
        let all = Comparison::new(&baseline, &candidate);
        assert_eq!(all.ratio, 887);
        assert_eq!(all.verdict(), Verdict::Pass);
    }

    #[test]
    fn comparison_ratio_is_swap_symmetric() {
        // Exact integer ratios in both directions ([500, 1000, 1000] vs [2000, 1000, 1000]):
        // middle pairs are (707, 1000) -> 840 and (1000, 1414) -> 1189.
        // Lower-median would give 707 * 1000 = 707_000; arithmetic mean would give 853 * 1207 = 1_029_571.
        let a = [10_000, 10_000, 10_000];
        let b = [5000, 10_000, 10_000];
        let ab = Comparison::new(&a, &b);
        let ba = Comparison::new(&b, &a);
        assert_eq!(ab.ratio, 840);
        assert_eq!(ba.ratio, 1189);
        let product = u64::from(ab.ratio) * u64::from(ba.ratio);
        assert!(
            (998_000..=1_000_000).contains(&product),
            "expected reciprocal ratios near 1.0, got {} * {} = {}",
            ab.ratio,
            ba.ratio,
            product,
        );

        // Full MAX_ROUNDS (120 pairs) bimodal split middle pair: (812, 970) -> 887 and
        // swapped (1030, 1230) -> 1125; product 997_875 vs old 812 * 1030 = 836_360.
        let base15 = [10_000; MAX_ROUNDS];
        let cand15 = [
            6800, 9700, 9700, 6800, 6800, 6800, 6800, 9700, 9700, 9700, 9700, 9700, 9700, 9700,
            14_000,
        ];
        let fwd = Comparison::new(&base15, &cand15);
        let rev = Comparison::new(&cand15, &base15);
        assert_eq!(fwd.ratio, 887);
        assert_eq!(rev.ratio, 1125);
        let product15 = u64::from(fwd.ratio) * u64::from(rev.ratio);
        assert!(
            (995_000..=1_005_000).contains(&product15),
            "expected 15-round reciprocal ratios near 1.0, got {} * {} = {}",
            fwd.ratio,
            rev.ratio,
            product15,
        );
    }

    #[test]
    fn identical_samples_yield_1000_and_pass() {
        let samples = [
            14_000, 9_800, 13_900, 10_100, 14_200, 9_750, 13_850, 10_200, 14_100, 9_900, 13_950,
            10_050, 14_050, 9_850, 13_800,
        ];
        for rounds in 1..=MAX_ROUNDS {
            let c = Comparison::new(&samples[..rounds], &samples[..rounds]);
            assert_eq!(c.ratio, 1000, "rounds={rounds}");
            assert!(c.passes(), "rounds={rounds}");
            assert_eq!(c.verdict(), Verdict::Pass, "rounds={rounds}");
        }
    }

    #[test]
    fn one_fast_round_does_not_bypass_early_confirmation() {
        // Two rounds 20% slower (800‰, outside MAX_TOLERANCE -> 825‰ cutoff) and one round 10%
        // faster (1100‰): pairs [800, 800, 800, 938, 938, 1100] give geometric midpoint 866‰,
        // which clears 825‰, yet a majority of the 3 initial rounds are outside tolerance and
        // must trigger confirmation rather than passing early.
        let baseline = [14_000, 14_000, 10_000];
        let candidate = [11_200, 11_200, 11_000];
        let first = Comparison::new(&baseline, &candidate);
        assert_eq!(first.ratio, 866);
        assert_eq!(first.tolerance, MAX_TOLERANCE);
        assert!(!first.passes());
        assert_eq!(first.verdict(), Verdict::Confirm);

        // Once confirmed across MAX_ROUNDS, a sustained 20% regression fails ...
        let mut reg_base = [14_000; MAX_ROUNDS];
        let mut reg_cand = [11_200; MAX_ROUNDS];
        reg_base[..ROUNDS].copy_from_slice(&baseline);
        reg_cand[..ROUNDS].copy_from_slice(&candidate);
        let reg = Comparison::new(&reg_base, &reg_cand);
        assert_eq!(reg.ratio, 800);
        assert_eq!(reg.verdict(), Verdict::Fail);

        // ... while ordinary follow-up rounds on identical code pass.
        let mut ok_base = [14_000; MAX_ROUNDS];
        let mut ok_cand = [14_000; MAX_ROUNDS];
        ok_base[..ROUNDS].copy_from_slice(&baseline);
        ok_cand[..ROUNDS].copy_from_slice(&candidate);
        let ok = Comparison::new(&ok_base, &ok_cand);
        assert_eq!(ok.verdict(), Verdict::Pass);
    }

    #[test]
    fn early_confirmation_uses_comparison_tolerance_and_keeps_full_batch_bimodal_resilience() {
        // Boundary at 1000 - MAX_TOLERANCE = 825‰: 824‰ is below cutoff -> Confirm; 825‰ reaches
        // it -> Pass.
        let just_below = Comparison::new(&[10_000, 10_000, 10_000], &[8_240, 8_240, 11_000]);
        assert!(just_below.ratio >= 1000 - just_below.tolerance);
        assert_eq!(just_below.verdict(), Verdict::Confirm);
        let at_cutoff = Comparison::new(&[10_000, 10_000, 10_000], &[8_250, 8_250, 11_000]);
        assert_eq!(at_cutoff.verdict(), Verdict::Pass);

        // Quiet 3-round batch at MIN_TOLERANCE (50‰ -> 950‰ cutoff): ratios [940, 940, 986]
        // produce midpoint 950‰, yet two rounds are below the comparison's own 950‰ cutoff.
        let quiet = Comparison::new(&[10_000, 10_000, 10_000], &[9_400, 9_400, 9_860]);
        assert_eq!(quiet.tolerance, MIN_TOLERANCE);
        assert_eq!(quiet.ratio, 950);
        assert!(!quiet.passes());
        assert_eq!(quiet.verdict(), Verdict::Confirm);

        // One zero-baseline round cannot mask two 20%-slower rounds in the initial batch.
        let zero_outlier = Comparison::new(&[0, 6_000, 6_000], &[5_900, 4_800, 4_800]);
        assert_eq!(zero_outlier.verdict(), Verdict::Confirm);

        // Full MAX_ROUNDS (15 rounds) preserves bimodal Hodges-Lehmann resilience even when a
        // bare majority (8 of 15) of individual paired rounds hit the slow regime (714‰) and the
        // remaining 7 hit the reciprocal fast regime (1400‰).
        let mut bimodal_base = [10_000; MAX_ROUNDS];
        let mut bimodal_cand = [14_000; MAX_ROUNDS];
        bimodal_base[..8].fill(14_000);
        bimodal_cand[..8].fill(10_000);
        let bimodal = Comparison::new(&bimodal_base, &bimodal_cand);
        assert_eq!(bimodal.ratio, 999);
        assert!(bimodal.passes());
        assert_eq!(bimodal.verdict(), Verdict::Pass);
    }
}
