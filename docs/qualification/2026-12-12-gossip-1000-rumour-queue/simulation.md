# Simulation output

`rounds_until_a_correlated_failure_is_known` in `tests/gossip_10k.rs`, debug build, through a temporary test that swept the sizes below.

## Before the fix, first sweep

```
1000 nodes, 1 dead, seed 1: Some(8) rounds
1000 nodes, 1 dead, seed 2: Some(7) rounds
1000 nodes, 1 dead, seed 3: Some(9) rounds
1000 nodes, 10 dead, seed 1: Some(10) rounds
1000 nodes, 10 dead, seed 2: Some(10) rounds
1000 nodes, 10 dead, seed 3: Some(10) rounds
1000 nodes, 100 dead, seed 1: Some(78) rounds
1000 nodes, 100 dead, seed 2: Some(77) rounds
1000 nodes, 100 dead, seed 3: Some(87) rounds
```

## Before the fix, second sweep

```
1000 nodes, 1 dead, seed 1: Some(8) rounds
1000 nodes, 1 dead, seed 2: Some(7) rounds
1000 nodes, 1 dead, seed 3: Some(9) rounds
1000 nodes, 10 dead, seed 1: Some(10) rounds
1000 nodes, 10 dead, seed 2: Some(10) rounds
1000 nodes, 10 dead, seed 3: Some(11) rounds
1000 nodes, 100 dead, seed 1: Some(81) rounds
1000 nodes, 100 dead, seed 2: Some(81) rounds
1000 nodes, 100 dead, seed 3: Some(88) rounds
300 nodes, 30 dead, seed 1: Some(22) rounds
300 nodes, 30 dead, seed 2: Some(24) rounds
300 nodes, 30 dead, seed 3: Some(20) rounds
500 nodes, 50 dead, seed 1: Some(39) rounds
500 nodes, 50 dead, seed 2: Some(31) rounds
500 nodes, 50 dead, seed 3: Some(35) rounds
```

## After the fix

```
1000 nodes, 1 dead, seed 1: Some(8) rounds
1000 nodes, 1 dead, seed 2: Some(7) rounds
1000 nodes, 1 dead, seed 3: Some(9) rounds
1000 nodes, 10 dead, seed 1: Some(9) rounds
1000 nodes, 10 dead, seed 2: Some(9) rounds
1000 nodes, 10 dead, seed 3: Some(9) rounds
1000 nodes, 100 dead, seed 1: Some(24) rounds
1000 nodes, 100 dead, seed 2: Some(22) rounds
1000 nodes, 100 dead, seed 3: Some(21) rounds
300 nodes, 30 dead, seed 1: Some(8) rounds
300 nodes, 30 dead, seed 2: Some(8) rounds
300 nodes, 30 dead, seed 3: Some(8) rounds
500 nodes, 50 dead, seed 1: Some(12) rounds
500 nodes, 50 dead, seed 2: Some(12) rounds
500 nodes, 50 dead, seed 3: Some(12) rounds
```

## The committed check before the fix

```
        FAIL [   0.225s] (1/2) reliaburger::gossip_10k a_correlated_failure_reaches_every_survivor_within_twelve_rounds
seed 1: every survivor held all 30 down after Some(22) rounds
seed 1: the failure news took Some(22) rounds
test a_correlated_failure_reaches_every_survivor_within_twelve_rounds ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.22s
```
