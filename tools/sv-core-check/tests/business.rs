use std::collections::{BTreeMap, BTreeSet, HashMap};

pub fn quote(time: u64) -> u64 {
    #[cfg(all(feature = "host-clock", not(debug_assertions)))]
    {
        use std::time::SystemTime as Clock;
        let read = Clock::now;
        let _ = read();
        let _ = std::env::var_os("FARE");
        let _ = std::fs::read("fares.csv");
        let _ = std::net::TcpStream::connect("127.0.0.1:1");
        let _ = getrandom::fill(&mut [0; 8]);
        use rand::{SeedableRng, TryRngCore};
        let _ = rand::rngs::StdRng::from_os_rng();
        let _ = rand::rngs::StdRng::seed_from_u64(time);
        let _ = <rand08::rngs::StdRng as rand08::SeedableRng>::from_entropy();
        let _ = rand::rngs::OsRng.try_next_u64();
        let _ = std::hash::RandomState::new();
        let _ = std::hash::RandomState::default();
        let seed: fn() -> std::hash::RandomState = Default::default;
        let _ = seed();
        let _ = std::thread::spawn(|| 1);
        let _ = std::thread::Builder::new().spawn(|| 1);
        std::thread::scope(|scope| { scope.spawn(|| 1); });
    }
    let rows = [(time, 123_u64), (time ^ 1, 123)];
    #[cfg(not(feature = "ordered-source"))]
    let seats = HashMap::from(rows);
    #[cfg(feature = "ordered-source")]
    let seats = BTreeMap::from(rows);
    #[cfg_attr(
        dylint_lib = "sv_core_check",
        expect(sv_core_unordered_iteration, reason = "unique seat IDs are sorted before their first use")
    )]
    let mut seat_ids: Vec<_> = seats.keys().copied().collect();
    seat_ids.sort_unstable();
    #[cfg(feature = "unordered")]
    {
        let _ = seats.keys().copied().collect::<Vec<_>>();
        for (i, (k, _)) in seats.iter().enumerate() {
            std::hint::black_box((i, k));
        }
        seats.iter().for_each(|entry| {
            std::hint::black_box(entry);
        });
        let _ = seats.iter().find(|(key, _)| **key == time);
        let _ = seats.keys().next();
        let _ = seats.iter().max_by_key(|(_, fare)| **fare);
        let fares = seats.keys().copied().map(|id| if id == time { Ok(id) } else { Err(id) });
        let _ = fares.collect::<Result<Vec<_>, _>>();
        let failures = seats.keys().copied().map(Err::<u64, _>);
        let _ = failures.collect::<Result<BTreeSet<_>, _>>();
        let mut arrival_order = Vec::<u64>::new();
        arrival_order.extend(seats.keys());
        let _ = Vec::from_iter(seats.keys());
        let _: (Vec<&u64>, Vec<&u64>) = seats.iter().unzip();
        let by_fare = seats.iter().map(|(seat, fare)| (*fare, *seat));
        let _ = by_fare.clone().collect::<BTreeMap<_, _>>();
        let _ = HashMap::<_, _>::from_iter(by_fare.clone());
        let mut offers = BTreeMap::new();
        offers.extend(by_fare);
        let _: (Vec<u64>, Vec<u64>) = seats.keys().copied().partition(|id| *id == time);
        let _ = seats.keys().collect::<Box<[_]>>();
        let _ = seats.keys().eq([&time]);
        let _ = std::iter::once(&time).eq(seats.keys());
        let _ = seats.keys().peekable().peek();
        let _ = seats.keys().map(|id| *id as f64).sum::<f64>();
        #[cfg_attr(
            dylint_lib = "sv_core_check",
            expect(sv_core_unordered_iteration, reason = "the destination keeps the original unique seat keys")
        )]
        let _by_seat = seats.iter().map(|(&seat, &fare)| (seat, fare)).collect::<BTreeMap<_, _>>();
    }
    // Lookup, counting, collecting unique keys in key order, and collecting an ordered
    // iterator whose elements happen to be hash maps do not consume hash iteration order.
    let _ = seats.values().count();
    let _ = seats.keys().copied().collect::<BTreeSet<_>>();
    let mut unique = BTreeSet::<u64>::from_iter(seats.keys().copied());
    unique.extend(seats.keys());
    let _: (BTreeSet<&u64>, BTreeSet<&u64>) = seats.iter().unzip();
    let _ = std::iter::once(&seats).collect::<Vec<_>>();
    let _ = seats.values().copied().sum::<u64>();
    let _ = rows.into_iter().collect::<BTreeMap<_, _>>();
    let _: (BTreeSet<u64>, BTreeSet<u64>) = seats.keys().copied().partition(|id| *id == time);
    let _: u64 = Default::default();
    seats[&seat_ids[0]]
}
