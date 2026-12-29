// Luma-only, bounded 4-neighbour high pass. No change to UV, smooth gradients
// or high-contrast edges. SSE2 is baseline on Windows x86-64.
pub(super) fn enhance(src: &[u8], dst: &mut [u8], motion: u32) {
    const W: usize = 1920;
    const SIZE: usize = W * 1080;
    if src.len() < SIZE || dst.len() < SIZE {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let max = _mm_set1_epi8(if motion > 16 { 2 } else { 4 });
        let threshold = _mm_set1_epi8(2);
        let limit = _mm_set1_epi8(40);
        let zero = _mm_setzero_si128();
        let load = |i: usize| _mm_loadu_si128(src.as_ptr().add(i).cast());
        for y in 1..1079 {
            for x in (8..W - 16).step_by(16) {
                let i = y * W + x;
                let p = load(i);
                let avg = _mm_avg_epu8(
                    _mm_avg_epu8(load(i - 1), load(i + 1)),
                    _mm_avg_epu8(load(i - W), load(i + W)),
                );
                let gain = |delta| {
                    let allowed = _mm_cmpeq_epi8(_mm_subs_epu8(delta, limit), zero);
                    let d = _mm_subs_epu8(delta, threshold);
                    _mm_and_si128(
                        allowed,
                        _mm_min_epu8(max, _mm_avg_epu8(zero, _mm_avg_epu8(zero, d))),
                    )
                };
                let plus = gain(_mm_subs_epu8(p, avg));
                let minus = gain(_mm_subs_epu8(avg, p));
                _mm_storeu_si128(
                    dst.as_mut_ptr().add(i).cast(),
                    _mm_subs_epu8(_mm_adds_epu8(p, plus), minus),
                );
            }
        }
    }
}
#[test]
fn bounded_edges_and_untouched_chroma() {
    let mut src = vec![100; 1920 * 1620];
    src[2000] = 120;
    src[2020] = 230;
    let mut dst = src.clone();
    enhance(&src, &mut dst, 0);
    assert_eq!(dst[2000], 124);
    assert_eq!(dst[2020], 230);
    assert_eq!(&dst[1920 * 1080..], &src[1920 * 1080..]);
    enhance(&src, &mut dst, 32);
    assert_eq!(dst[2000], 122);
}
