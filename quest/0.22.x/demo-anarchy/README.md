# Demo anarchy visuals and game-like CARLA controls

## Goal

Make both interactive demos (`demo/boy` + `rs/moq-boy` and `demo/carla`) clearly
show when other people are controlling them (including their live inputs) and
replace CARLA's teleop keyboard, gear-interlock, and e-stop friction with
game-like WASD driving under blended multi-driver anarchy.

## Plan

All children run in parallel with zero file overlap and additive status
payloads so web UIs and workers degrade cleanly across mixed versions (with
CARLA's legacy gear-shift guard and earliest-active `driver` field preserving
mixed-version driving).

## Related

- [moq.dev demo update](https://github.com/moq-dev/moq.dev/issues/368) - bump submodule and update `/carla` and `/boy` copy once these quests land
