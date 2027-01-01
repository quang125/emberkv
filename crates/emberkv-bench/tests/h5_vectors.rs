use std::fmt::Write as _;

use emberkv_bench::workload::{key_for, value_for, Rng, Scramble, Workload, Zipf, SEED};

const WARMUP_SEED_SALT: u64 = 0x5741_524D_5550_5345;

struct Vector {
    seed: u64,
    stream: u64,
    window: Option<u64>,
    keys: u64,
    zipf: f64,
    key_id: u64,
    key_size: usize,
    value_size: usize,
    expected: &'static str,
}

// These fixed vectors were computed with an independent Python 3 port of
// workload.rs and the A/B/C worker draw order. The same text is printed by
// h5_driver selftest with these arguments and --draws 8.
const VECTORS: &[Vector] = &[
    Vector {
        seed: SEED,
        stream: 3,
        window: None,
        keys: 1_009,
        zipf: 0.99,
        key_id: 42,
        key_size: 16,
        value_size: 1024,
        expected: "raw stream rank key permutation A B C
1929643835173102612 13032586211363184114 4 87 194 W:194 R:194 R:194
13524559512243170715 18307533154256928799 0 194 116 R:87 R:87 R:87
1768221608323351038 8160075767551973924 38 827 855 W:116 R:116 R:116
2045953696665234807 13277080996324631962 4 87 186 W:194 R:194 R:194
2087693562975467549 14881532415511619951 1 116 87 W:194 R:194 R:194
8369455713334511687 15556590742328006136 1 116 398 R:398 R:398 R:398
12802594892415436933 13189017324665682483 4 87 866 R:243 R:243 R:243
3800159020560313999 17633247750029460669 0 194 395 R:350 R:350 R:350
key=0000000000000042
value_fnv1a64=ac356e43dc642f55
",
    },
    Vector {
        seed: u64::MAX,
        stream: 63,
        window: Some(4),
        keys: 9_223_372_036_854_775_835,
        zipf: 0.0,
        key_id: u64::MAX,
        key_size: 20,
        value_size: 37,
        expected: "raw stream rank key permutation A B C
16490336266968443936 8952794340815598207 4476397170407799116 4476397170407799116 3183715526376546907 R:6201536980814425178 R:6201536980814425178 R:6201536980814425178
16834447057089888969 12403073961628850321 6201536980814425178 6201536980814425178 8263955078192058334 R:5345544545284471836 R:5345544545284471836 R:5345544545284471836
4048727598324417001 3600741807957052859 1800370903978526434 1800370903978526434 8196609192233162503 R:1154359566190240189 R:1154359566190240189 R:1154359566190240189
7862637804313477842 10691089090568943641 5345544545284471836 5345544545284471836 3739296695465178886 R:4146702315729583992 R:4146702315729583992 R:4146702315729583992
13015481187462834606 7842109843495334277 3921054921747667149 3921054921747667149 8724855632062947211 W:5806637078978823039 R:5806637078978823039 R:5806637078978823039
15212506146343009075 2308719132380480372 1154359566190240189 1154359566190240189 935936434639211820 R:3929929070476290796 R:3929929070476290796 R:3929929070476290796
17388166129998380965 249668832457070651 124834416228535325 124834416228535325 1907295130694516954 R:4961538383858590801 R:4961538383858590801 R:4961538383858590801
4638043754431676516 8293404631459167960 4146702315729583992 4146702315729583992 3855277164599020145 W:6886274219231846929 R:6886274219231846929 R:6886274219231846929
key=18446744073709551615
value_fnv1a64=b98f2d491bf30185
",
    },
    Vector {
        seed: 17,
        stream: 0,
        window: Some(0),
        keys: 1_000_003,
        zipf: 1.0,
        key_id: 1_000_002,
        key_size: 12,
        value_size: 257,
        expected: "raw stream rank key permutation A B C
9260656408219841379 1054666281125012449 438729 758724 373469 R:545808 R:545808 R:545808
7220676901988789713 15611085160982711501 4 545808 77712 R:855144 R:855144 R:855144
6056616057409641356 1490375712475976550 312161 439094 342055 W:879750 R:879750 R:879750
4130155771025092611 4868942312157373592 22292 855144 497401 W:373469 R:373469 R:373469
318372821541199966 13525114623080100804 25 561719 545808 R:478073 R:478073 R:478073
1502954475416400618 5873798587371435506 10168 879750 711462 W:187486 W:187486 R:187486
578614372503024644 10831337317087471684 211 276086 277210 R:926205 R:926205 R:926205
12055495660123309877 17389076309324915166 0 373469 774127 R:343572 R:343572 R:343572
key=000001000002
value_fnv1a64=47540421c9d7e4db
",
    },
];

#[test]
fn h5_driver_vectors_match_emberkv_bench() {
    for v in VECTORS {
        let seed = v
            .window
            .map_or(v.seed, |n| Rng::stream(v.seed ^ WARMUP_SEED_SALT, n).0);
        let mut raw = Rng(v.seed);
        let mut draws = Rng::stream(seed, v.stream);
        let mut ranks = Rng::stream(seed, v.stream);
        let mut streams = [Workload::A, Workload::B, Workload::C]
            .map(|workload| (workload, Rng::stream(seed, v.stream)));
        let zipf = Zipf::new(v.keys, v.zipf);
        let scramble = Scramble::new(v.keys);
        let mut text = String::from("raw stream rank key permutation A B C\n");
        for i in 0..8 {
            let before = ranks.0;
            let rank = zipf.sample(&mut ranks);
            let key = zipf.sample_key(&mut Rng(before));
            let permutation = scramble.key_of(i % v.keys);
            write!(
                text,
                "{} {} {rank} {key} {permutation}",
                raw.next_u64(),
                draws.next_u64()
            )
            .unwrap();
            for (workload, rng) in &mut streams {
                let op = if rng.below(100) < u64::from(workload.get_pct()) {
                    'R'
                } else {
                    'W'
                };
                write!(text, " {op}:{}", zipf.sample_key(rng)).unwrap();
            }
            text.push('\n');
        }
        let key = key_for(v.key_id, v.key_size);
        let key = std::str::from_utf8(&key).unwrap();
        let hash = value_for(v.key_id, v.value_size)
            .into_iter()
            .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            });
        writeln!(text, "key={key}\nvalue_fnv1a64={hash:016x}").unwrap();
        assert_eq!(text, v.expected, "seed {}, stream {}", v.seed, v.stream);
    }
}
