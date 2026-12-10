//! kani sidecar for ruling A (wake-abort recount of summary num_messages).
//! The kernel is the copy `kernel/wake_count.rs`, included by relative path. The extraction
//! that moves it into crates/ is `extraction.patch` (not applied on this branch).
#![allow(dead_code)]

#[path = "../kernel/wake_count.rs"]
mod wake_count;

#[cfg(kani)]
mod proofs {
    use super::wake_count::{count_nonempty_lines, recount_num_messages};

    /// Spec, written without a state machine: find each '\n'-delimited segment [start, end) and
    /// count it when any byte in it is non-whitespace (ASCII whitespace: space \t \n \x0b \x0c \r).
    fn oracle(bytes: &[u8]) -> usize {
        let mut n = 0;
        let mut start = 0;
        while start <= bytes.len() {
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'\n' {
                end += 1;
            }
            let mut k = start;
            let mut any = false;
            while k < end {
                if !matches!(bytes[k], b' ' | b'\t' | b'\x0b' | b'\x0c' | b'\r') {
                    any = true;
                }
                k += 1;
            }
            if any {
                n += 1;
            }
            start = end + 1;
        }
        n
    }

    fn check_count<const N: usize>() {
        let buf: [u8; N] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= N);
        for i in 0..N {
            kani::assume(buf[i] < 128);
        }
        // ASCII by the assumes above; skips core's utf8 validation loop (the part CBMC chokes on).
        let text = unsafe { core::str::from_utf8_unchecked(&buf[..len]) };
        assert_eq!(count_nonempty_lines(text), oracle(&buf[..len]));
        kani::cover!(oracle(&buf[..len]) >= 2);
        kani::cover!(len == N && oracle(&buf[..len]) == 0);
    }

    /// H1: every ASCII text up to N bytes: the kernel count equals the record count.
    #[kani::proof]
    #[kani::unwind(10)]
    fn h1_n6() {
        check_count::<6>();
    }
    #[kani::proof]
    #[kani::unwind(14)]
    fn h1_n10() {
        check_count::<10>();
    }

    /// H2: ruling A at the wake-abort site. updates.jsonl holds `p` prior records, optional
    /// blank/whitespace lines, CRLF or LF endings, an optional trailing newline, and the wake's
    /// own prompt record appended or not (the ul in {P, W} interleaving of SpawnWakeN). The
    /// summary's prior value `before` is any usize. The restored count is exactly the records.
    fn wake_abort(consistent_prior: bool) {
        let p: usize = kani::any();
        kani::assume(p <= 3);
        let appended: bool = kani::any();
        let crlf: bool = kani::any();
        let blank_mid: bool = kani::any();
        let trailing_nl: bool = kani::any();
        let before: usize = kani::any();
        if consistent_prior {
            // the summary was in step with updates.jsonl before the wake: before == p
            kani::assume(before == p);
        }

        let mut buf = [0u8; 48];
        let mut n = 0usize;
        let total = p + appended as usize;
        let mut i = 0;
        while i < total {
            buf[n] = b'{';
            buf[n + 1] = b'}';
            n += 2;
            if i + 1 < total || trailing_nl {
                if crlf {
                    buf[n] = b'\r';
                    n += 1;
                }
                buf[n] = b'\n';
                n += 1;
            }
            if blank_mid && i + 1 < total {
                buf[n] = b' ';
                buf[n + 1] = b'\n';
                n += 2;
            }
            i += 1;
        }
        // built from ASCII bytes only
        let text = unsafe { core::str::from_utf8_unchecked(&buf[..n]) };
        assert_eq!(recount_num_messages(Some(text), before), total);
        kani::cover!(total == 4 && crlf && blank_mid && trailing_nl);
        kani::cover!(before != total);
        kani::cover!(before == total);
    }

    #[kani::proof]
    #[kani::unwind(40)]
    fn h2_recount_equals_records_for_any_prior_and_interleaving() {
        wake_abort(false);
    }

    /// H2b: same, with the realistic prior (summary == records before the wake). The only way to
    /// disagree is the wake's own prompt update landing in updates.jsonl: the 3-vs-4 of 3fc11ae59.
    #[kani::proof]
    #[kani::unwind(40)]
    fn h2b_recount_after_a_consistent_prior() {
        wake_abort(true);
    }

    /// H3: the documented fallback. An unreadable updates.jsonl keeps the prior value.
    #[kani::proof]
    fn h3_unreadable_log_keeps_prior() {
        let before: usize = kani::any();
        assert_eq!(recount_num_messages(None, before), before);
    }

    /// H4: any valid UTF-8 up to 4 bytes (non-ASCII whitespace too): no panic, and the count
    /// never exceeds the number of '\n' bytes plus one.
    #[kani::proof]
    #[kani::unwind(6)]
    fn h4_total_on_any_utf8() {
        let buf: [u8; 4] = kani::any();
        if let Ok(text) = core::str::from_utf8(&buf) {
            let nl = buf.iter().filter(|&&b| b == b'\n').count();
            assert!(count_nonempty_lines(text) <= nl + 1);
        }
    }
}

#[cfg(test)]
mod differential {
    use super::wake_count::count_nonempty_lines;

    /// The pre-extraction form (78146120c `count_updates_lines` body).
    fn lines_form(text: &str) -> usize {
        text.lines().filter(|line| !line.trim().is_empty()).count()
    }

    /// Exhaustive over a 9-char alphabet (ASCII, NBSP, EM SPACE, U+0085, CRLF pieces) up to 6 chars.
    #[test]
    fn chars_loop_equals_lines_form_exhaustively() {
        let alpha = ['a', ' ', '\t', '\r', '\n', '\u{a0}', '\u{2003}', '\u{85}', 'é'];
        let mut checked = 0u64;
        for len in 0..=6u32 {
            let total = (alpha.len() as u64).pow(len);
            for mut code in 0..total {
                let mut s = String::new();
                for _ in 0..len {
                    s.push(alpha[(code % alpha.len() as u64) as usize]);
                    code /= alpha.len() as u64;
                }
                assert_eq!(count_nonempty_lines(&s), lines_form(&s), "{s:?}");
                checked += 1;
            }
        }
        assert_eq!(checked, 597871);
    }
}
