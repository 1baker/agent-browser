use image::RgbImage;

const COLORS: usize = 256;
const BINS: usize = 32 * 32 * 32;

#[derive(Default)]
struct Bin {
    count: u32,
    totals: [u32; 3],
}

fn key([r, g, b]: [u8; 3]) -> usize {
    (usize::from(r >> 3) << 10) | (usize::from(g >> 3) << 5) | usize::from(b >> 3)
}

fn axis(key: usize, channel: usize) -> usize {
    (key >> (10 - 5 * channel)) & 31
}

/// Split occupied RGB bins on their widest channel at the weighted median.
/// Every output register is the mean of the frame pixels assigned to it.
fn partition(
    bins: &[Bin],
    keys: &mut [usize],
    budget: usize,
    palette: &mut Vec<[u8; 3]>,
    registers: &mut [u8],
) {
    if budget == 1 || keys.len() == 1 {
        let mut count = 0_u64;
        let mut totals = [0_u64; 3];
        for &key in keys.iter() {
            registers[key] = palette.len() as u8;
            count += u64::from(bins[key].count);
            for (total, value) in totals.iter_mut().zip(bins[key].totals) {
                *total += u64::from(value);
            }
        }
        palette.push(totals.map(|total| ((100 * total + 255 * count / 2) / (255 * count)) as u8));
        return;
    }

    let mut lows = [31; 3];
    let mut highs = [0; 3];
    let mut count = 0_u64;
    for &key in keys.iter() {
        count += u64::from(bins[key].count);
        for channel in 0..3 {
            let value = axis(key, channel);
            lows[channel] = lows[channel].min(value);
            highs[channel] = highs[channel].max(value);
        }
    }
    let channel = (0..3)
        .rev()
        .max_by_key(|&channel| highs[channel] - lows[channel])
        .unwrap();
    keys.sort_unstable_by_key(|&key| (axis(key, channel), key));
    let half = count.div_ceil(2);
    let mut split = 1;
    let mut cumulative = u64::from(bins[keys[0]].count);
    while split < keys.len() - 1 && cumulative < half {
        cumulative += u64::from(bins[keys[split]].count);
        split += 1;
    }
    let (left, right) = keys.split_at_mut(split);
    // Give any unused slots from a sparse partition to its neighbour.
    let left_budget = (budget / 2)
        .max(budget.saturating_sub(right.len()))
        .min(left.len());
    partition(bins, left, left_budget, palette, registers);
    partition(bins, right, budget - left_budget, palette, registers);
}

pub(super) fn index(image: &RgbImage) -> (Vec<[u8; 3]>, Vec<u8>) {
    let mut bins = Vec::new();
    bins.resize_with(BINS, Bin::default);
    for pixel in image.pixels() {
        let bin = &mut bins[key(pixel.0)];
        bin.count += 1;
        for (total, channel) in bin.totals.iter_mut().zip(pixel.0) {
            *total += u32::from(channel);
        }
    }
    let mut keys: Vec<_> = (0..BINS).filter(|&key| bins[key].count != 0).collect();
    let mut registers = vec![0; BINS];
    let mut palette = Vec::with_capacity(COLORS.min(keys.len()));
    if !keys.is_empty() {
        let budget = COLORS.min(keys.len());
        partition(&bins, &mut keys, budget, &mut palette, &mut registers);
    }
    let indices = image
        .pixels()
        .map(|pixel| registers[key(pixel.0)])
        .collect();
    (palette, indices)
}
