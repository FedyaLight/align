use super::{
    AudioAnalysisSource, ClipId, FINE_SAMPLE_RATE, MatchEvidence, MatchPolicy, Pair,
    PairAlignmentPoint, PairwiseMatch, WindowProvider, fit,
};
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

type FluxPlans = (Arc<dyn RealToComplex<f64>>, Arc<dyn ComplexToReal<f64>>);

fn flux_plans(len: usize) -> FluxPlans {
    fn plan(len: usize) -> FluxPlans {
        let mut planner = RealFftPlanner::<f64>::new();
        (planner.plan_fft_forward(len), planner.plan_fft_inverse(len))
    }
    static PLANS: OnceLock<FluxPlans> = OnceLock::new();
    if len == 2048 {
        PLANS.get_or_init(|| plan(2048)).clone()
    } else {
        plan(len)
    }
}

fn fft_dot_products(query: &[u8], reference: &[u8]) -> Vec<f64> {
    let m = query.len();
    let positions = reference.len() - m + 1;
    let fft_len = (m * 4).next_power_of_two().max(2048);
    let step = fft_len - m + 1;
    let (forward, inverse) = flux_plans(fft_len);
    let mut query_buf = forward.make_input_vec();
    for (dst, &value) in query_buf.iter_mut().zip(query.iter().rev()) {
        *dst = f64::from(value);
    }
    let mut query_spec = forward.make_output_vec();
    forward.process(&mut query_buf, &mut query_spec).unwrap();
    let mut chunk = forward.make_input_vec();
    let mut spectrum = forward.make_output_vec();
    let mut output = inverse.make_output_vec();
    let mut scratch = forward.make_scratch_vec();
    let mut inv_scratch = inverse.make_scratch_vec();
    let mut dots = Vec::with_capacity(positions);
    for start in (0..positions).step_by(step) {
        chunk.fill(0.);
        let end = start.saturating_add(fft_len).min(reference.len());
        for (dst, &value) in chunk.iter_mut().zip(&reference[start..end]) {
            *dst = f64::from(value);
        }
        forward
            .process_with_scratch(&mut chunk, &mut spectrum, &mut scratch)
            .unwrap();
        for (value, &q) in spectrum.iter_mut().zip(&query_spec) {
            *value *= q;
        }
        inverse
            .process_with_scratch(&mut spectrum, &mut output, &mut inv_scratch)
            .unwrap();
        dots.extend(
            output[m - 1..m - 1 + step.min(positions - start)]
                .iter()
                .map(|value| (value / fft_len as f64).round()),
        );
    }
    dots
}

// Search for a whole short take in a longer recording. Exclude the first hop
// (the extractor starts with an empty previous spectrum). Pearson correlation
// removes differences in flux level between microphones.
fn unique_flux_peak(query: &[u8], reference: &[u8]) -> Option<f64> {
    let query = query.get(1..)?;
    if query.is_empty() || reference.len() < query.len() {
        return None;
    }
    let m = query.len();
    let positions = reference.len() - m + 1;
    let n = query.len() as f64;
    let sum = query.iter().map(|&v| f64::from(v)).sum::<f64>();
    let energy = query.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() - sum * sum / n;
    if energy < 100. {
        return None;
    }
    let mut prefix_y = Vec::with_capacity(reference.len() + 1);
    let mut prefix_yy = Vec::with_capacity(reference.len() + 1);
    prefix_y.push(0u64);
    prefix_yy.push(0u64);
    for &value in reference {
        let value = u64::from(value);
        prefix_y.push(prefix_y.last().unwrap() + value);
        prefix_yy.push(prefix_yy.last().unwrap() + value * value);
    }
    let dots = (m.saturating_mul(positions) > 32_768).then(|| fft_dot_products(query, reference));
    let mut scores = Vec::with_capacity(positions);
    let mut best = (0, 0.);
    for i in 0..positions {
        let ys = (prefix_y[i + m] - prefix_y[i]) as f64;
        let yy = (prefix_yy[i + m] - prefix_yy[i]) as f64;
        let xy = dots.as_ref().map_or_else(
            || {
                query
                    .iter()
                    .zip(&reference[i..i + m])
                    .map(|(&a, &b)| u32::from(a) * u32::from(b))
                    .sum::<u32>() as f64
            },
            |dots| dots[i],
        );
        let variance = yy - ys * ys / n;
        let score = if variance > 100. {
            (xy - sum * ys / n) / (energy * variance).sqrt()
        } else {
            0.
        };
        if score > best.1 {
            best = (i, score);
        }
        scores.push(score);
    }
    (best.1 >= 0.55
        && scores
            .iter()
            .enumerate()
            .all(|(i, &s)| i.abs_diff(best.0) <= 2 || s + 0.10 < best.1))
    .then_some((best.0 as f64 - 1.) * 0.064)
}

/// Rescue only whole short Balanced queries, after landmark refinement. Three
/// disjoint waveform observations must support one offset across the take.
/// Longer or partial overlaps remain the responsibility of the landmark path.
pub fn recover_short_takes(
    envelopes: &[(ClipId, Vec<u8>)],
    refined: &[PairwiseMatch],
    constraints: &[crate::SyncConstraint],
    policy: &MatchPolicy,
    sources: &HashMap<ClipId, AudioAnalysisSource>,
    provider: &dyn WindowProvider,
    cancel: &std::sync::atomic::AtomicBool,
) -> Vec<PairwiseMatch> {
    let mut placed = crate::matcher::matched_ids(refined);
    let mut recovered = Vec::new();
    let mut budget = 100_000_000usize;
    for (id, query) in envelopes {
        if placed.contains(id) || !(110..=500).contains(&query.len()) {
            continue;
        }
        for (other, reference) in envelopes {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return recovered;
            }
            if other == id
                || reference.len() < query.len()
                || crate::SyncConstraint::rejects_pair(constraints, id, other)
            {
                continue;
            }
            let span_positions = reference.len() - query.len() + 2;
            let direct_cost = query.len().saturating_mul(span_positions);
            let cost = if direct_cost <= 32_768 {
                direct_cost
            } else {
                span_positions.saturating_mul(24)
            };
            if cost > budget {
                continue;
            }
            budget -= cost;
            let Some(offset) = unique_flux_peak(query, reference) else {
                continue;
            };
            if crate::SyncConstraint::rejects_alignment(constraints, id, other, offset) {
                continue;
            }
            let span = (query.len() - 1) as f64 * 0.064;
            let mut m = PairwiseMatch {
                left: id.clone(),
                right: other.clone(),
                rate: 1.,
                offset,
                confidence: 0.,
                anchors: 0,
                left_start_seconds: 0.,
                left_end_seconds: span,
                covered_seconds: span,
                residual_seconds: 0.,
                alignment_points: Vec::new(),
                evidence: MatchEvidence::Waveform,
            };
            let pair = Pair {
                m: &m,
                left_duration: span,
                right_duration: (reference.len() - 1) as f64 * 0.064,
                left_source: sources.get(id).copied().unwrap_or_default(),
                right_source: sources.get(other).copied().unwrap_or_default(),
                provider,
            };
            let obs = pair.observe(&[0.16, 0.5, 0.84], 2.1);
            if obs.len() != 3
                || obs.iter().any(|o| o.quality < 0.65)
                || obs
                    .windows(2)
                    .any(|w| w[1].left - w[0].left < 2.1 || w[1].right - w[0].right < 2.1)
            {
                continue;
            }
            let fit = fit(&obs, false);
            if obs
                .iter()
                .any(|o| (o.right - o.left - fit.offset).abs() > 0.002)
                || crate::SyncConstraint::rejects_alignment(constraints, id, other, fit.offset)
            {
                continue;
            }
            m.confidence = obs.iter().map(|o| o.quality).fold(0.95, f64::min);
            if m.confidence < policy.minimum_confidence(id, other) {
                continue;
            }
            m.offset = fit.offset;
            m.anchors = obs.len();
            m.left_start_seconds = obs[0].left;
            m.left_end_seconds = obs[2].left;
            m.covered_seconds = m.left_end_seconds - m.left_start_seconds;
            m.residual_seconds = fit.residual.max(1. / FINE_SAMPLE_RATE);
            m.alignment_points = [m.left_start_seconds, m.left_end_seconds]
                .map(|left| PairAlignmentPoint {
                    left,
                    right: left + m.offset,
                })
                .to_vec();
            recovered.push(m);
            placed.insert(id.clone());
            placed.insert(other.clone());
            break;
        }
    }
    recovered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(len: usize, mut state: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 32) as u8
            })
            .collect()
    }

    #[test]
    fn fft_matches_scalar_dots_and_rejects_near_ties_across_chunks() {
        let query = bytes(185, 17);
        let mut reference = bytes(7000, 91);
        reference[3900..4085].copy_from_slice(&query);
        let dots = fft_dot_products(&query[1..], &reference);
        for (i, &dot) in dots.iter().enumerate() {
            let scalar: u32 = query[1..]
                .iter()
                .zip(&reference[i..i + 184])
                .map(|(&a, &b)| u32::from(a) * u32::from(b))
                .sum();
            assert_eq!(dot, f64::from(scalar), "lag {i}");
        }
        assert_eq!(unique_flux_peak(&query, &reference), Some(3900. * 0.064));
        reference[100..285].copy_from_slice(&query);
        reference[100] ^= 1;
        assert_eq!(unique_flux_peak(&query, &reference), None);
    }

    #[test]
    fn rescues_short_take_near_long_reference_tail() {
        struct Mock;
        impl WindowProvider for Mock {
            fn window(
                &self,
                _: &ClipId,
                start: f64,
                _: f64,
                _: AudioAnalysisSource,
            ) -> Option<super::super::AudioWindow> {
                let samples = bytes(16_384, 77)
                    .into_iter()
                    .map(|v| f32::from(v) - 128.)
                    .collect();
                Some(super::super::AudioWindow {
                    start,
                    sample_rate: FINE_SAMPLE_RATE,
                    samples,
                })
            }
        }
        let query = bytes(185, 23);
        let mut reference = bytes(300_000, 97);
        let start = 299_700;
        reference[start..start + query.len()].copy_from_slice(&query);
        let matches = recover_short_takes(
            &[(ClipId::new("q"), query), (ClipId::new("r"), reference)],
            &[],
            &[],
            &MatchPolicy::default(),
            &HashMap::new(),
            &Mock,
            &std::sync::atomic::AtomicBool::new(false),
        );
        assert_eq!(matches.len(), 1);
        assert!((matches[0].offset - start as f64 * 0.064).abs() < 0.002);
    }
}
