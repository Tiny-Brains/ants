//! The season contract is shared across a wave. Its exit is private per match.
use super::*;

fn wave(seeds: &[u64], settings: Value) -> Result<Value, Fault> {
    invoke(
        "tb.ants.worldgen",
        json!({
            "seeds": seeds, "map": boards::json(boards::DUEL), "max_turns": 150,
            "powerplay": settings
        }),
    )
}

#[test]
fn exit_follows_the_inclusive_last_food_turn() {
    for (base, spread, first, last) in
        [(0, 100, 1, 101), (100, 30, 101, 131), (1, 0, 2, 2), (149, 0, 150, 150), (0, 1, 1, 2)]
    {
        let p = crate::food::Powerplay::read(
            &json!({"powerplay":{
                "enabled":true, "end_turn":base, "end_randomness":spread
            }}),
            150,
        )
        .unwrap()
        .unwrap();
        let mut seen = [false; 151];
        for seed in 0..4096 {
            let n = p.exit(seed);
            assert!((first..=last).contains(&n));
            seen[n as usize] = true;
        }
        assert!(seen[first as usize..=last as usize].iter().all(|&hit| hit));
    }
}

#[test]
fn malformed_or_out_of_bounds_ranges_are_refused() {
    for p in [
        json!(true),
        json!({}),
        json!({"end_turn":0}),
        json!({"end_turn":0,"end_randomness":0,"enabled":"true"}),
        json!({"end_turn":0,"end_randomness":0,"enabled":null}),
        json!({"end_turn":150,"end_randomness":0}),
        json!({"end_turn":149,"end_randomness":1}),
        json!({"end_turn":150,"end_randomness":2}),
        json!({"end_turn":1,"end_randomness":-1}),
        json!({"end_turn":65535,"end_randomness":2}),
        json!({"end_turn":1,"end_randomness":0,"start_turn":1}),
    ] {
        assert_eq!(wave(&[1], p).unwrap_err().code, "BAD_POWERPLAY");
    }
}

#[test]
fn disabled_flag_plays_exactly_like_a_legacy_match() {
    let legacy = wave(&[7, 42], Value::Null).unwrap();
    for rule in [
        json!({"enabled":false}),
        json!({"enabled":false,"end_turn":0,"end_randomness":0}),
        json!({"enabled":false,"end_turn":10,"end_randomness":5}),
    ] {
        assert_eq!(wave(&[7, 42], rule).unwrap(), legacy);
    }
}

#[test]
fn two_configured_zeros_keep_parity_above_default_max_turns() {
    let build = |powerplay: Value| {
        invoke(
            "tb.ants.worldgen",
            json!({
                "seeds": [7], "map": boards::json(boards::DUEL), "max_turns": 2000,
                "powerplay": powerplay
            }),
        )
        .unwrap()
    };
    let rule = json!({"enabled":true,"end_turn":0,"end_randomness":0});
    assert_eq!(build(rule), build(Value::Null));
}

#[test]
fn invalid_max_turns_is_refused() {
    for bad in [json!(-1), json!("150"), json!(1.5), json!(65536)] {
        let err = invoke(
            "tb.ants.worldgen",
            json!({"seeds": [1], "map": boards::json(boards::DUEL), "max_turns": bad}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_MAX_TURNS");
    }
}

#[test]
fn codec_rejects_out_of_bounds_powerplay_exit() {
    let w = wave(&[42], json!({"end_turn":2,"end_randomness":4})).unwrap();
    let mut raw = crate::codec::b64_decode(w["wave_state"].as_str().unwrap()).unwrap();
    // wave u16 (2) + seed u64 (8) + turn u16 (2) + max_turns u16 (2) = offset 14 for powerplay_exit
    raw[14..16].copy_from_slice(&151u16.to_le_bytes());
    let tampered = crate::codec::b64_encode(&raw);
    assert!(unpack(&tampered).is_none());
}

#[test]
fn two_configured_zeros_play_exactly_like_a_legacy_match() {
    let rule = json!({"enabled":true,"end_turn":0,"end_randomness":0});
    let w = wave(&[7, 42], rule).unwrap();
    let legacy = wave(&[7, 42], Value::Null).unwrap();
    assert_eq!(w, legacy);
    let mut state = w["wave_state"].clone();
    for _ in 0..24 {
        let out =
            invoke("tb.ants.step", json!({"wave_state":state,"actions":[[],[],[],[]]})).unwrap();
        for d in out["replay_delta"].as_array().unwrap() {
            assert!(d.get("powerplay_exit").is_none());
        }
        state = out["wave_state"].clone();
        let wave = unpack(state.as_str().unwrap()).unwrap();
        assert!(wave.matches.iter().all(|m| m.powerplay_exit.is_none()));
    }
}

#[test]
fn sampled_zero_keeps_turn_zero_and_then_stops() {
    let p = json!({"end_turn":0,"end_randomness":1});
    let seeds: Vec<u64> = (0..16).collect();
    let w = wave(&seeds, p).unwrap();
    let batch = unpack(w["wave_state"].as_str().unwrap()).unwrap();
    assert!(batch.matches.iter().any(|m| m.powerplay_exit == Some(1)));
    assert!(batch.matches.iter().any(|m| m.powerplay_exit == Some(2)));
    assert!(batch.matches.iter().all(|m| matches!(m.powerplay_exit, Some(1 | 2))));
}

#[test]
fn cutoff_is_independent_of_wave_order_and_hidden_from_observations() {
    let p = json!({"end_turn":0,"end_randomness":100});
    let w = wave(&[4, 7, 4], p.clone()).unwrap();
    let state = &w["wave_state"];
    let matches = unpack(state.as_str().unwrap()).unwrap().matches;
    assert_eq!(matches[0].powerplay_exit, matches[2].powerplay_exit);
    assert_ne!(matches[0].powerplay_exit, matches[1].powerplay_exit);
    let one = wave(&[7], p).unwrap();
    let single = unpack(one["wave_state"].as_str().unwrap()).unwrap();
    assert_eq!(matches[1].powerplay_exit, single.matches[0].powerplay_exit);
    let legacy = wave(&[4, 7, 4], Value::Null).unwrap();
    let observe = |s: &Value| invoke("tb.ants.observe", json!({"wave_state":s})).unwrap();
    assert_eq!(observe(state), observe(&legacy["wave_state"]));
}

#[test]
fn one_turn_allows_one_spawn_cycle_and_no_deferred_placements() {
    let mut m = fed(40, 40, 1, 1);
    m.powerplay_exit = Some(1);
    crate::food::spawn(&mut m);
    assert_eq!(m.food.len(), 2);
    let existing = m.food.clone();
    m.turn = 1;
    m.pending_food.push(m.g.at(7, 7));
    crate::food::spawn(&mut m);
    assert_eq!(m.food, existing);
    assert!(m.pending_food.is_empty());
    assert_eq!(m.food_extra, 0);
}

#[test]
fn collection_and_hive_spawning_continue_after_exit() {
    let mut m = fed(40, 40, 1, 1);
    m.powerplay_exit = Some(1);
    m.turn = 1;
    m.food.push(m.g.at(3, 4));
    play(&mut m, &["-"], &["-"]);
    assert!(m.food.is_empty());
    assert_eq!(m.hive[0], 1);
    play(&mut m, &["-"], &["-"]);
    assert_eq!(m.mine(0).len(), 2);
    assert_eq!(m.hive[0], 0);
}

#[test]
fn replay_preserves_the_exit_and_food_on_every_frame() {
    let w = wave(&[42], json!({"end_turn":2,"end_randomness":4})).unwrap();
    let mut state = w["wave_state"].clone();
    let mut deltas = Vec::new();
    let mut expected = Vec::new();
    for turn in 0..24 {
        let out = invoke("tb.ants.step", json!({"wave_state":state,"actions":[[],[]]})).unwrap();
        let d = out["replay_delta"][0].clone();
        assert_eq!(d.get("powerplay_exit").is_some(), turn == 0);
        deltas.push(d);
        state = out["wave_state"].clone();
        let m = &unpack(state.as_str().unwrap()).unwrap().matches[0];
        assert_eq!(json!(m.powerplay_exit), deltas[0]["powerplay_exit"]);
        expected.push(m.food.iter().map(|&pos| observe::rc(&m.g, pos)).collect::<Vec<_>>());
    }
    let mut payload =
        json!({"seed":42,"map":boards::json(boards::DUEL),"max_turns":150,"deltas":deltas});
    let ranged = crate::replay::decode_range(&payload, 1, expected.len() as u16).unwrap();
    let frames = ranged["frames"].as_array().unwrap();
    assert_eq!(frames.len(), expected.len());
    for (i, food) in expected.iter().enumerate() {
        let f = crate::replay::decode(&payload, (i + 1) as u16).unwrap();
        assert_eq!(f["food"], json!(food));
        assert_eq!(frames[i]["food"], json!(food));
    }
    payload["deltas"][0]["powerplay_exit"] = json!(0);
    assert!(crate::replay::decode(&payload, 1).is_err());
    payload["deltas"][0]["powerplay_exit"] = json!(151);
    assert!(crate::replay::decode(&payload, 1).is_err());
    payload["deltas"][0]["powerplay_exit"] = Value::Null;
    assert!(crate::replay::decode(&payload, 1).is_ok());
}
