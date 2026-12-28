//! Repetition in a single stream of reasoning. Never examine user input,
//! tool output or visible text, where verbatim repetition can be intentional.

const MIN_BYTES: usize = 4096;
const COPIES: usize = 5;
const MAX_PERIOD: usize = 4096;
const WINDOW: usize = COPIES * MAX_PERIOD;
const STRIDE: usize = 512;

/// Keep one bounded suffix. Check at byte boundaries independent of provider
/// chunking, including when one event contains many copies of a whole passage.
/// Comparisons use the original bytes, so the period may span UTF-8 fragments.
pub(super) fn repeating(tail: &mut Vec<u8>, delta: &str) -> bool {
    let mut bytes = delta.as_bytes();
    while !bytes.is_empty() {
        if tail.len() == WINDOW * 2 {
            tail.drain(..WINDOW);
        }
        let step = bytes.len().min(STRIDE - tail.len() % STRIDE);
        tail.extend_from_slice(&bytes[..step]);
        bytes = &bytes[step..];
        let end = tail.len();
        if end < MIN_BYTES || !end.is_multiple_of(STRIDE) {
            continue;
        }
        // An exact periodic suffix agrees with itself shifted by one period.
        // Short periods (including whitespace) must repeat for at least 4 KiB.
        for period in 1..=MAX_PERIOD.min(end / COPIES) {
            let start = end - MIN_BYTES.max(period * COPIES);
            if tail[end - 1] == tail[end - period - 1]
                && tail[start..end - period] == tail[start + period..end]
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_a_period_across_fragment_boundaries_and_discards_the_prefix() {
        let passage = (0..501)
            .map(|i| char::from_u32(0x4e00 + i).unwrap())
            .collect::<String>();
        let mut tail = Vec::new();
        assert!(!repeating(&mut tail, "A different prefix."));
        assert!(!repeating(&mut tail, &passage.repeat(COPIES - 1)));
        assert!(
            passage
                .chars()
                .cycle()
                .take(2 * 501)
                .any(|c| repeating(&mut tail, c.encode_utf8(&mut [0; 4])))
        );
        assert!(repeating(&mut Vec::new(), &passage.repeat(COPIES + 1)));
    }

    #[test]
    fn changing_steps_and_short_runs_do_not_match_and_memory_is_bounded() {
        let mut tail = Vec::new();
        for i in 0..4096 {
            let line = format!("Inspecting function {i} and checking the caller.\n");
            assert!(!repeating(&mut tail, &line));
            assert!(tail.len() <= WINDOW * 2);
        }
        tail.clear();
        assert!(!repeating(&mut tail, &" ".repeat(MIN_BYTES - 1)));
        assert!(repeating(&mut tail, " "));
        tail.clear();
        assert!(!repeating(&mut tail, " "));
    }
}
