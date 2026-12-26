pub const MIN: usize = 256 << 10;
pub const MAX: usize = 4 << 20;

const AVERAGE: usize = 1 << 20;
const STRICT: u64 = !0 << (64 - 22);
const LOOSE: u64 = !0 << (64 - 18);

const GEAR: [u64; 256] = gear();

const fn gear() -> [u64; 256] {
    let mut table = [0; 256];
    let mut state = 0u64;
    let mut at = 0;
    while at < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[at] = value ^ (value >> 31);
        at += 1;
    }
    table
}

pub fn cut(data: &[u8]) -> usize {
    if data.len() <= MIN {
        return data.len();
    }
    let end = data.len().min(MAX);
    let middle = end.min(AVERAGE);
    let mut hash = 0u64;
    for (range, mask) in [(MIN..middle, STRICT), (middle..end, LOOSE)] {
        for at in range {
            hash = (hash << 1).wrapping_add(GEAR[data[at] as usize]);
            if hash & mask == 0 {
                return at + 1;
            }
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::noise;

    fn pieces(mut data: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        while !data.is_empty() {
            let (piece, rest) = data.split_at(cut(data));
            out.push(piece);
            data = rest;
        }
        out
    }

    #[test]
    fn sizes_stay_in_bounds() {
        let data = noise(40 << 20);
        let pieces = pieces(&data);
        let (last, full) = pieces.split_last().unwrap();
        assert!(full.iter().all(|piece| (MIN..=MAX).contains(&piece.len())));
        assert!(last.len() <= MAX);
        assert!((20..80).contains(&pieces.len()), "{} pieces", pieces.len());
        assert_eq!(cut(&vec![0; 5 << 20]), MAX);
    }

    #[test]
    fn an_insert_only_touches_nearby_pieces() {
        let old = noise(20 << 20);
        let mut new = old.clone();
        new.splice(7 << 20..7 << 20, *b"tuff");
        let before = pieces(&old);
        let kept = pieces(&new)
            .iter()
            .filter(|piece| before.contains(piece))
            .count();
        assert!(kept + 3 >= before.len());
    }
}
