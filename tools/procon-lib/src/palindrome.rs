//! Palindrome Algorithms
//!
//! - Manacher's algorithm

/// Manacher's algorithm for finding palindromes
///
/// Returns array where:
/// - radius[2*i] = radius of palindrome centered between s[i-1] and s[i]
/// - radius[2*i+1] = radius of palindrome centered at s[i]
///
/// Radius means the number of characters on each side (excluding center for odd).
///
/// # Complexity
/// O(N)
///
/// # Example
/// ```
/// use procon_lib::palindrome::manacher;
///
/// let s = b"abacaba";
/// let radius = manacher(s);
///
/// // Longest palindrome centered at index 3 ('c')
/// // "abacaba" has radius 3 (extends 3 chars each side)
/// assert_eq!(radius[7], 3);  // 2*3+1 = 7 is center of 'c'
/// ```
pub fn manacher(s: &[u8]) -> Vec<usize> {
    let n = s.len();
    if n == 0 {
        return vec![];
    }

    // Even positions are gaps, so every byte (including '^', '#' and '$') is data.
    let mut radius = vec![0; 2 * n + 1];
    let (mut center, mut right) = (0, 0);
    for i in 0..radius.len() {
        let mut span = 0;
        if i < right {
            span = (right - i).min(radius[2 * center - i]);
        }
        while span < i && i + span + 1 < radius.len() {
            let left = i - span - 1;
            if left % 2 == 1 && s[left / 2] != s[(i + span).div_ceil(2)] {
                break;
            }
            span += 1;
        }
        radius[i] = span;
        if i + span > right {
            center = i;
            right = i + span;
        }
    }
    for span in &mut radius {
        *span /= 2;
    }
    radius
}

/// Get longest palindromic substring
///
/// # Returns
/// (start_index, length)
///
/// # Example
/// ```
/// use procon_lib::palindrome::longest_palindrome;
///
/// let s = b"babad";
/// let (start, len) = longest_palindrome(s);
/// // Either "bab" or "aba"
/// assert_eq!(len, 3);
/// ```
pub fn longest_palindrome(s: &[u8]) -> (usize, usize) {
    let mut longest = (0, 0);
    for (center, odd, radius) in centers(s) {
        let len = 2 * radius + usize::from(odd);
        if len > longest.1 {
            longest = (center - radius, len);
        }
    }
    longest
}

/// Check if entire string is palindrome
///
/// # Example
/// ```
/// use procon_lib::palindrome::is_palindrome;
///
/// assert!(is_palindrome(b"racecar"));
/// assert!(is_palindrome(b"abba"));
/// assert!(!is_palindrome(b"hello"));
/// ```
pub fn is_palindrome(s: &[u8]) -> bool {
    let n = s.len();
    for i in 0..n / 2 {
        if s[i] != s[n - 1 - i] {
            return false;
        }
    }
    true
}

/// Count palindromic substrings
///
/// # Example
/// ```
/// use procon_lib::palindrome::count_palindromes;
///
/// assert_eq!(count_palindromes(b"aaa"), 6);  // a, a, a, aa, aa, aaa
/// assert_eq!(count_palindromes(b"abc"), 3);  // a, b, c
/// ```
pub fn count_palindromes(s: &[u8]) -> usize {
    s.len() + manacher(s).iter().sum::<usize>()
}

/// Get all palindrome centers with their radii
///
/// # Returns
/// Vec of (center_index, is_odd, radius)
/// - center_index: index in original string
/// - is_odd: true if palindrome has odd length
/// - radius: number of characters on each side
pub fn palindrome_centers(s: &[u8]) -> Vec<(usize, bool, usize)> {
    centers(s).collect()
}

fn centers(s: &[u8]) -> impl Iterator<Item = (usize, bool, usize)> {
    manacher(s)
        .into_iter()
        .enumerate()
        .filter_map(|(i, radius)| {
            let odd = i % 2 == 1;
            (odd || radius > 0).then_some((i / 2, odd, radius))
        })
}

/// Palindrome factorization
///
/// Returns minimum number of palindromes that s can be split into.
///
/// # Complexity
/// O(N^2) with Manacher preprocessing
///
/// # Example
/// ```
/// use procon_lib::palindrome::min_palindrome_cuts;
///
/// assert_eq!(min_palindrome_cuts(b"aab"), 2);  // "aa" + "b"
/// assert_eq!(min_palindrome_cuts(b"aba"), 1);  // "aba"
/// ```
pub fn min_palindrome_cuts(s: &[u8]) -> usize {
    let n = s.len();
    if n == 0 {
        return 0;
    }

    let radius = manacher(s);

    let mut dp = vec![n; n + 1];
    dp[0] = 0;

    for end in 1..=n {
        for start in 0..end {
            // The center of s[start..end] has doubled coordinate start + end.
            if radius[start + end] >= (end - start) / 2 {
                dp[end] = dp[end].min(dp[start] + 1);
            }
        }
    }

    dp[n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_short_byte_strings_match_direct_palindrome_checks() {
        for n in 0..=7 {
            for mask in 0..(1 << n) {
                let s: Vec<_> = (0..n)
                    .map(|i| if mask & (1 << i) == 0 { b'^' } else { b'$' })
                    .collect();
                let mut count = 0;
                let mut longest = (0, 0);
                let mut parts = vec![n; n + 1];
                parts[0] = 0;
                for start in 0..n {
                    for end in start + 1..=n {
                        if is_palindrome(&s[start..end]) {
                            count += 1;
                            if end - start > longest.1 {
                                longest = (start, end - start);
                            }
                            parts[end] = parts[end].min(parts[start] + 1);
                        }
                    }
                }
                assert_eq!(count_palindromes(&s), count, "{s:?}");
                assert_eq!(longest_palindrome(&s), longest, "{s:?}");
                assert_eq!(min_palindrome_cuts(&s), parts[n], "{s:?}");
            }
        }
    }

    #[test]
    fn test_manacher() {
        let s = b"abacaba";
        let radius = manacher(s);

        // Center at 'c' (index 3)
        // radius[7] should be 3 (full string is palindrome)
        assert_eq!(radius[7], 3);
    }

    #[test]
    fn test_manacher_even() {
        let s = b"abba";
        let radius = manacher(s);

        // Center between 'b' and 'b'
        // radius[4] should be 2
        assert_eq!(radius[4], 2);
    }

    #[test]
    fn test_longest_palindrome() {
        let s = b"babad";
        let (start, len) = longest_palindrome(s);
        assert_eq!(len, 3);

        // Verify it's actually a palindrome
        let substr = &s[start..start + len];
        assert!(is_palindrome(substr));
    }

    #[test]
    fn test_is_palindrome() {
        assert!(is_palindrome(b"racecar"));
        assert!(is_palindrome(b"abba"));
        assert!(is_palindrome(b"a"));
        assert!(is_palindrome(b""));
        assert!(!is_palindrome(b"hello"));
    }

    #[test]
    fn test_count_palindromes() {
        assert_eq!(count_palindromes(b"aaa"), 6);
        assert_eq!(count_palindromes(b"abc"), 3);
        assert_eq!(count_palindromes(b"abba"), 6); // a, b, b, a, bb, abba
    }

    #[test]
    fn test_min_palindrome_cuts() {
        assert_eq!(min_palindrome_cuts(b"aab"), 2);
        assert_eq!(min_palindrome_cuts(b"aba"), 1);
        assert_eq!(min_palindrome_cuts(b"abc"), 3);
    }
}
