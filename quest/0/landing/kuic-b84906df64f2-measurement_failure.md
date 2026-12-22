# [S] Measure the kuic landing check on b84906df64f2 on main

## Goal

The landing check `kuic` could not measure landing `b84906df64f2ba8f2085adf605f75c8f8d5afbfc` ([#13092](https://github.com/moq-dev/moq/pull/13092)) on `main`. Fix what kept it from measuring and delete this quest; until a measurement succeeds, the landing stays eligible for batch counting. quest-land filed it from the check's push run.

## Plan

- The count failed. See the run log.

Landing evidence:

- Check: `kuic`
- Landing: `b84906df64f2ba8f2085adf605f75c8f8d5afbfc`
- Pull request: [#13092](https://github.com/moq-dev/moq/pull/13092)
- Run: [kuic landing count run 51148813899 attempt 1](https://github.com/moq-dev/moq/actions/runs/51148813899)
- Run ID: `51148813899`
- Attempt: `1`
- Outcome: `measurement_failure`
