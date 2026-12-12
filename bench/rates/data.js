window.BENCHMARK_DATA = {
  "lastUpdate": 1797119919740,
  "repoUrl": "https://github.com/moq-dev/moq",
  "entries": {
    "MoQ nightly throughput": [
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f13283b302ea86fb2f76af59f75489ab9a262c80",
          "message": "feat(demo): add a CARLA teleop demo (#5621)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\nCo-authored-by: Luke Curley <432854+kixelated@users.noreply.github.com>\nCo-authored-by: GPT-5 <noreply@openai.com>",
          "timestamp": "2026-10-20T08:39:45Z",
          "url": "https://github.com/moq-dev/moq/commit/f13283b302ea86fb2f76af59f75489ab9a262c80"
        },
        "date": 1792501729806,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 330.61717879371423,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1864.3908258919935,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 13386.52917542947,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 13536.15343744316,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4773.530415276492,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1781.7785492381206,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4550.6631106118075,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 68.57644331298096,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 576.9053249794918,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6949.068050052492,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7498.932208324513,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 742.4256301338369,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 546.3557964426078,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 706.7389730720178,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.6973,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 65.0804,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.4462,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 76.6543,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.3545,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 66.4884,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.6273,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 7.878258191352555,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 66.91970569545633,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 324.824124434807,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 249.9026737171371,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 93.92616427500664,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 75.5348243626966,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 98.23303577568466,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 8.510143280415337,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 75.61966349493792,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 179.9551313807728,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 139.92725347415907,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 255.09232390058236,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 359.6937203472361,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 375.06165422718584,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 1.2201502247878746,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 15.26567024796719,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 206.7443329341433,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 333.2107246728338,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 26.270390812226157,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 14.19046995386741,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 20.89563526470326,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.1255339297791611,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 10.293224316676707,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 215.9159136936877,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 342.8043642694111,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 17.54562608035285,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 12.209100429732274,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 19.94464761894559,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f13283b302ea86fb2f76af59f75489ab9a262c80",
          "message": "feat(demo): add a CARLA teleop demo (#5621)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\nCo-authored-by: Luke Curley <432854+kixelated@users.noreply.github.com>\nCo-authored-by: GPT-5 <noreply@openai.com>",
          "timestamp": "2026-10-20T08:39:45Z",
          "url": "https://github.com/moq-dev/moq/commit/f13283b302ea86fb2f76af59f75489ab9a262c80"
        },
        "date": 1792520372361,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 330.61717879371423,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1864.3908258919935,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 13386.52917542947,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 13536.15343744316,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4773.530415276492,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1781.7785492381206,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4550.6631106118075,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 68.57644331298096,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 576.9053249794918,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6949.068050052492,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7498.932208324513,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 742.4256301338369,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 546.3557964426078,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 706.7389730720178,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.6973,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 65.0804,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.4462,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 76.6543,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.3545,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 66.4884,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.6273,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 7.878258191352555,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 66.91970569545633,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 324.824124434807,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 249.9026737171371,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 93.92616427500664,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 75.5348243626966,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 98.23303577568466,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 8.510143280415337,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 75.61966349493792,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 179.9551313807728,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 139.92725347415907,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 255.09232390058236,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 359.6937203472361,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 375.06165422718584,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 1.2201502247878746,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 15.26567024796719,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 206.7443329341433,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 333.2107246728338,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 26.270390812226157,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 14.19046995386741,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 20.89563526470326,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.1255339297791611,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 10.293224316676707,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 215.9159136936877,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 342.8043642694111,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 17.54562608035285,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 12.209100429732274,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 19.94464761894559,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f13283b302ea86fb2f76af59f75489ab9a262c80",
          "message": "feat(demo): add a CARLA teleop demo (#5621)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\nCo-authored-by: Luke Curley <432854+kixelated@users.noreply.github.com>\nCo-authored-by: GPT-5 <noreply@openai.com>",
          "timestamp": "2026-10-20T08:39:45Z",
          "url": "https://github.com/moq-dev/moq/commit/f13283b302ea86fb2f76af59f75489ab9a262c80"
        },
        "date": 1792520489882,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 330.61717879371423,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1864.3908258919935,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 13386.52917542947,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 13536.15343744316,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4773.530415276492,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1781.7785492381206,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4550.6631106118075,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 68.57644331298096,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 576.9053249794918,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6949.068050052492,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7498.932208324513,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 742.4256301338369,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 546.3557964426078,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 706.7389730720178,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.6973,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 65.0804,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.4462,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 76.6543,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.3545,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 66.4884,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.6273,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 7.878258191352555,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 66.91970569545633,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 324.824124434807,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 249.9026737171371,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 93.92616427500664,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 75.5348243626966,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 98.23303577568466,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 8.510143280415337,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 75.61966349493792,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 179.9551313807728,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 139.92725347415907,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 255.09232390058236,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 359.6937203472361,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 375.06165422718584,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 1.2201502247878746,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 15.26567024796719,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 206.7443329341433,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 333.2107246728338,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 26.270390812226157,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 14.19046995386741,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 20.89563526470326,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.1255339297791611,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 10.293224316676707,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 215.9159136936877,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 342.8043642694111,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 17.54562608035285,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 12.209100429732274,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 19.94464761894559,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Melanie Riise",
            "username": "mriise",
            "email": "me@mriise.net"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "bc64b9c52561209322dcb8dec9992bf867f499f7",
          "message": "fix(net): refuse a revoked subscription while its SUBSCRIBE is still pending (#6061)\n\nCo-authored-by: Claude Fable 5.1 <noreply@anthropic.com>\nCo-authored-by: Luke Curley <kixelated@gmail.com>",
          "timestamp": "2026-10-21T05:04:56Z",
          "url": "https://github.com/moq-dev/moq/commit/bc64b9c52561209322dcb8dec9992bf867f499f7"
        },
        "date": 1792589089380,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 309.3294828850396,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1693.2144899606355,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 13121.348576875549,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 12930.840076190672,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4591.929660828687,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1440.1863917549833,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4089.450256411346,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 69.00923986155097,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 573.8050708612742,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6770.954200328875,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 6653.394355687621,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 739.584759589979,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 527.5857041911794,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 703.7809192604783,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.8466,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 65.0058,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.0986,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 76.1506,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.287,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 66.1839,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.4222,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 9.470939254803463,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 75.91909956031502,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 263.2174991458219,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 208.79732695072462,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 110.7332142985536,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 84.42893452389855,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 114.15437411983261,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 8.958541219437958,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 78.15264837396677,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 203.090572208818,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 136.82860866010185,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 220.5088931812131,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 368.8718363093468,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 369.95216879236466,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 1.0299207233016494,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 13.623504694366623,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 211.07132540226806,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 449.79315777574067,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 26.114897045392546,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 14.875761099080242,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 19.259224050419736,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.2873199202936298,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 11.611788465030175,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 224.60740709567045,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 345.7455099905332,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 19.66044002639729,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 13.421516137663613,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 22.407625383024705,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "33940b6e336133a64d8601f42833f91708a7fd35",
          "message": "test(cli): cover listener admission deadlines in process (#6234)\n\nCo-authored-by: GPT-6 <noreply@openai.com>\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-10-22T11:33:11Z",
          "url": "https://github.com/moq-dev/moq/commit/33940b6e336133a64d8601f42833f91708a7fd35"
        },
        "date": 1792677140315,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 270.4881344952873,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1755.735840648112,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 13782.948836293244,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 13743.372190313807,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4494.171047318294,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1680.6309674220038,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4363.595301439181,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 67.43395219676479,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 575.2687410223352,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 7331.481703502511,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7867.946985682597,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 746.9347276744635,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 557.6553219098396,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 723.3713074219598,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.7383,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 64.9541,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.4395,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 77.0724,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.3578,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 66.4434,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.7525,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 9.847689548227644,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 83.98330672738886,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 340.1087452682043,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 257.89804151807147,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 123.20521589568209,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 95.32213887482007,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 126.72613154667019,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 8.636144432195568,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 75.8465007998364,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 201.77527526303933,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 141.58210109432073,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 261.556898269975,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 351.7567446861209,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 386.02930935711504,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 1.1104356138399525,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 14.443692802588332,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 239.91555803779988,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 324.83859961316597,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 26.47405737481137,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 14.759806036563829,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 18.894786802516435,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.2531183293697403,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 11.61376257338948,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 273.926524014353,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 479.55923662999743,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 20.145000556860186,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 13.445339745169651,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 21.43102843647428,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4381af6f07e32d594036723f80d298b67e60085f",
          "message": "docs(go): define deterministic reservation release with Update(0) (#6424)\n\nCo-authored-by: GPT-6 <noreply@openai.com>",
          "timestamp": "2026-10-23T09:04:12Z",
          "url": "https://github.com/moq-dev/moq/commit/4381af6f07e32d594036723f80d298b67e60085f"
        },
        "date": 1792761476725,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 265.0530775247672,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1627.5535369387355,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 12952.915287528189,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 13156.184645964227,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4424.715688522233,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1483.2562308293377,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4093.5394129659767,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 65.61700393011247,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 549.1763876343099,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6857.11635649123,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7022.892354843222,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 729.0912493552148,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 522.8568017671663,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 697.101006186387,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.4812,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 64.2783,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.6333,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 76.6362,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.0902,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 65.9293,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.3498,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 8.995242669822892,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 72.88173209794759,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 263.86540765949286,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 209.2504547400224,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 108.86020118571197,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 83.54089634902907,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 115.0579013467587,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 9.363908280816027,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 79.53703731420524,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 201.22344124455947,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 140.03227257050196,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 251.84103398189052,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 479.99506971791277,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 458.608609770824,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 1.0222957695697894,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 14.632847897033683,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 227.53295331143732,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 337.2355536695705,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 29.19253720539338,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 14.321099514366418,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 20.085717656624837,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.3039578749934406,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 12.142528832452934,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 228.74045258042497,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 345.62517745065065,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 21.559310869641823,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 14.048873262436238,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 23.466458890729445,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "0513c07369357ae0ecd6109d0f6afc61d16b597f",
          "message": "fix(net)!: ranges refuse what the wire drops (#6519)\n\nCo-authored-by: Luke Curley <432854+kixelated@users.noreply.github.com>\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-10-24T09:10:41Z",
          "url": "https://github.com/moq-dev/moq/commit/0513c07369357ae0ecd6109d0f6afc61d16b597f"
        },
        "date": 1792845817678,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 274.8124417285045,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1629.8091902375106,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 12446.823514425781,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 12808.08752686475,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4451.492219140088,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1436.6496078761727,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4014.1738958709143,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 65.42522298061196,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 551.660867532652,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6863.667132293942,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7181.126355930812,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 721.5484115980297,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 520.2598374927071,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 692.0579814014745,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.2778,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 64.6282,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 82.4501,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 76.606,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 67.1696,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 65.8639,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 67.4077,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 7.621073933135635,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 61.2544759155259,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 291.21217531372616,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 236.29950548665997,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 89.0201773432865,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 69.86250374303795,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 89.8112855774153,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 9.17426579508784,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 76.94467576712324,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 205.8049783631095,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 134.7533169547812,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 242.16671431371216,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 342.5112642956048,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 369.4377298846058,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 0.8937594282330467,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 13.951543272328525,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 265.57564450845734,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 450.1776685658549,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 21.83613429046926,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 12.585216534991092,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 21.684649905433673,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.2367414168214794,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 11.215997363256012,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 222.23343495896813,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 340.6783767063627,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 20.25947737446759,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 13.244073054356639,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 22.217046378630574,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "66af72315bd333d09199ecd0efee699c9e9e23bd",
          "message": "feat(stats)!: publish groups as tracks of one node broadcast (#6428)\n\nCo-authored-by: Luke Curley <432854+kixelated@users.noreply.github.com>\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-10-25T06:44:52Z",
          "url": "https://github.com/moq-dev/moq/commit/66af72315bd333d09199ecd0efee699c9e9e23bd"
        },
        "date": 1792934182873,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-ffi/rust-net/throughput/size=100/pub=1/sub=1",
            "value": 273.2640017181239,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=1",
            "value": 1743.1945416806489,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=65536/pub=1/sub=1",
            "value": 13458.814059980125,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1048576/pub=1/sub=1",
            "value": 13911.630119319221,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=1/sub=4",
            "value": 4489.610596618695,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=1",
            "value": 1699.9299984407278,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-net/throughput/size=1024/pub=4/sub=4",
            "value": 4325.300294268949,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=100/pub=1/sub=1",
            "value": 65.05035089742736,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=1",
            "value": 547.3347736830398,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=65536/pub=1/sub=1",
            "value": 6579.095811127843,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1048576/pub=1/sub=1",
            "value": 7401.0512050579655,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=1/sub=4",
            "value": 723.2366303600033,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=1",
            "value": 534.3830455767664,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/rust-ffi/throughput/size=1024/pub=4/sub=4",
            "value": 700.4611811940292,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=100/pub=1/sub=1",
            "value": 22.1946,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=1",
            "value": 62.9015,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=65536/pub=1/sub=1",
            "value": 79.4111,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1048576/pub=1/sub=1",
            "value": 74.1392,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=1/sub=4",
            "value": 65.3411,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=1",
            "value": 64.0188,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/cpp/throughput/size=1024/pub=4/sub=4",
            "value": 65.4568,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=100/pub=1/sub=1",
            "value": 7.739116617414411,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=1",
            "value": 59.269717322503375,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=65536/pub=1/sub=1",
            "value": 281.6631529465674,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1048576/pub=1/sub=1",
            "value": 230.06552254755707,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=1/sub=4",
            "value": 83.50427437482088,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=1",
            "value": 67.71530870945028,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/dart/throughput/size=1024/pub=4/sub=4",
            "value": 87.99555628374247,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=100/pub=1/sub=1",
            "value": 9.126832934812088,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=1",
            "value": 78.14441798215091,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=1/sub=4",
            "value": 197.08735757386796,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=1",
            "value": 138.07077677307223,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1024/pub=4/sub=4",
            "value": 259.67000202800284,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=1048576/pub=1/sub=1",
            "value": 349.7532645022352,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/go/throughput/size=65536/pub=1/sub=1",
            "value": 375.2971456362266,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=100/pub=1/sub=1",
            "value": 0.8958277914403403,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=1",
            "value": 15.33148898937301,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=65536/pub=1/sub=1",
            "value": 246.7886821857732,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1048576/pub=1/sub=1",
            "value": 329.81824420810216,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=1/sub=4",
            "value": 26.198711189989698,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=1",
            "value": 9.925315979547179,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/kotlin/throughput/size=1024/pub=4/sub=4",
            "value": 24.458314470929086,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=100/pub=1/sub=1",
            "value": 1.3029121365612355,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=1",
            "value": 12.090159846946571,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=65536/pub=1/sub=1",
            "value": 228.1547961064669,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1048576/pub=1/sub=1",
            "value": 352.7317014129771,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=1/sub=4",
            "value": 20.973715497467175,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=1",
            "value": 13.713101027090769,
            "unit": "MB/s"
          },
          {
            "name": "bench-ffi/python/throughput/size=1024/pub=4/sub=4",
            "value": 22.12156591345346,
            "unit": "MB/s"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "997ae1196c9b92de5a4e7cebb49318064d4e6df8",
          "message": "perf(net): a JS fill probe costs what changed, not every unknown run (#8550)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-11-12T15:07:17Z",
          "url": "https://github.com/moq-dev/moq/commit/997ae1196c9b92de5a4e7cebb49318064d4e6df8"
        },
        "date": 1794506673448,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 442,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 441,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 19,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 217,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 448,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 454,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "7df2ebf21cb053871fb5a61571789697879c002f",
          "message": "feat(net): a reader on a failed copy continues on the held re-offer (#8546)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-11-13T13:47:35Z",
          "url": "https://github.com/moq-dev/moq/commit/7df2ebf21cb053871fb5a61571789697879c002f"
        },
        "date": 1794588563878,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 463,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 457,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 224,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 461,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 456,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "dependabot[bot]",
            "username": "dependabot[bot]",
            "email": "49699333+dependabot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4fec611d4f6f87037175f24d37cd2f741d5aaeb3",
          "message": "build(deps): bump the cargo group with 18 updates (#8695)\n\nSigned-off-by: dependabot[bot] <support@github.com>\nCo-authored-by: dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>\nCo-authored-by: Luke Curley <kixelated@gmail.com>\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-11-14T13:15:40Z",
          "url": "https://github.com/moq-dev/moq/commit/4fec611d4f6f87037175f24d37cd2f741d5aaeb3"
        },
        "date": 1794670826594,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 449,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 455,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 207,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 459,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 460,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "dependabot[bot]",
            "username": "dependabot[bot]",
            "email": "49699333+dependabot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "505a86f17309411e7d27de062007b217de267de6",
          "message": "build(deps): bump rust-overlay from `d3fe742` to `51c6dc4` in the nix group (#8841)\n\nSigned-off-by: dependabot[bot] <support@github.com>\nCo-authored-by: dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-15T14:14:28Z",
          "url": "https://github.com/moq-dev/moq/commit/505a86f17309411e7d27de062007b217de267de6"
        },
        "date": 1794761009859,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 763,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 725,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 19,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 342,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 763,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 757,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Franz Heinzmann",
            "username": "Frando",
            "email": "frando@unbiskant.org"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "13e593cdb1c9bc6c12b6e0d142eadcaae716f470",
          "message": "fix(moq-video)!: drive the portal through ashpd's async-io backend (#8891)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\nCo-authored-by: Luke Curley <kixelated@gmail.com>",
          "timestamp": "2026-11-16T14:24:17Z",
          "url": "https://github.com/moq-dev/moq/commit/13e593cdb1c9bc6c12b6e0d142eadcaae716f470"
        },
        "date": 1794852108072,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 439,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 431,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 206,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 440,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 422,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cd9a8e9ccfa54adac587ad8fe153cc2a919bdcd0",
          "message": "feat(net)!: lite-07 drops a group reset to make room, and YIELDED waits for lite-08 (#8965)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\nCo-authored-by: quest fixer <quest-fixer@localhost>",
          "timestamp": "2026-11-17T15:31:38Z",
          "url": "https://github.com/moq-dev/moq/commit/cd9a8e9ccfa54adac587ad8fe153cc2a919bdcd0"
        },
        "date": 1794939327424,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 444,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 402,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 19,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 214,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 450,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 443,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a4fa80a74722f14737f1977b4fd6f510ed2c0eb2",
          "message": "fix(js/net): a relay judges a relayed FETCH by its own budget (#9175)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-11-19T15:15:35Z",
          "url": "https://github.com/moq-dev/moq/commit/a4fa80a74722f14737f1977b4fd6f510ed2c0eb2"
        },
        "date": 1795111399321,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 428,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 442,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 223,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 469,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 462,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "moq-bot[bot]",
            "username": "moq-bot[bot]",
            "email": "186640430+moq-bot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a759e4cf6466a758eeb39de8d3f982a616472d65",
          "message": "chore: bump quest to v0.23.0 (#9233)\n\nCo-authored-by: moq-bot <moq-bot@users.noreply.github.com>",
          "timestamp": "2026-11-20T15:34:06Z",
          "url": "https://github.com/moq-dev/moq/commit/a759e4cf6466a758eeb39de8d3f982a616472d65"
        },
        "date": 1795196503001,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 450,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 439,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 229,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 453,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 435,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "moq-bot[bot]",
            "username": "moq-bot[bot]",
            "email": "186640430+moq-bot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "9df4313aba06ba32907da7ba128b796f76d4c444",
          "message": "chore: bump quest to v0.23.1 (#9302)\n\nCo-authored-by: moq-bot <moq-bot@users.noreply.github.com>",
          "timestamp": "2026-11-21T14:47:44Z",
          "url": "https://github.com/moq-dev/moq/commit/9df4313aba06ba32907da7ba128b796f76d4c444"
        },
        "date": 1795280313978,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 447,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 439,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 224,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 444,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 451,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "dependabot[bot]",
            "username": "dependabot[bot]",
            "email": "49699333+dependabot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "628ff8199d81c08d381f70382df0b2a3e487021c",
          "message": "build(deps): bump the nix group with 2 updates (#9414)\n\nSigned-off-by: dependabot[bot] <support@github.com>\nCo-authored-by: dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-22T14:14:13Z",
          "url": "https://github.com/moq-dev/moq/commit/628ff8199d81c08d381f70382df0b2a3e487021c"
        },
        "date": 1795365781034,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 419,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 412,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 200,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 422,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 430,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "moq-bot[bot]",
            "username": "moq-bot[bot]",
            "email": "186640430+moq-bot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "420b8dcb0d9fc1693a90d0cabb6a77e88970c944",
          "message": "chore: bump quest to v0.27.0 (#9615)\n\nCo-authored-by: moq-bot <moq-bot@users.noreply.github.com>",
          "timestamp": "2026-11-25T17:18:39Z",
          "url": "https://github.com/moq-dev/moq/commit/420b8dcb0d9fc1693a90d0cabb6a77e88970c944"
        },
        "date": 1795636387731,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 439,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 404,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 208,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 438,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 433,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "moq-bot[bot]",
            "username": "moq-bot[bot]",
            "email": "186640430+moq-bot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f7a41c3ea52fa6b12c6bf698142f428c24ea673b",
          "message": "chore: bump quest to v0.29.0 (#9782)\n\nCo-authored-by: moq-bot <moq-bot@users.noreply.github.com>",
          "timestamp": "2026-11-27T16:49:34Z",
          "url": "https://github.com/moq-dev/moq/commit/f7a41c3ea52fa6b12c6bf698142f428c24ea673b"
        },
        "date": 1795808059623,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 433,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 422,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 167,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 429,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 435,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "moq-bot[bot]",
            "username": "moq-bot[bot]",
            "email": "186640430+moq-bot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f101d7908e28dc257311dc4502d4919b1d4c75a7",
          "message": "chore: bump quest to v0.31.0 (#9849)\n\nCo-authored-by: moq-bot <moq-bot@users.noreply.github.com>",
          "timestamp": "2026-11-28T15:36:40Z",
          "url": "https://github.com/moq-dev/moq/commit/f101d7908e28dc257311dc4502d4919b1d4c75a7"
        },
        "date": 1795894078949,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 396,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 399,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 158,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 394,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 403,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3be969a376c0b2b8e45daafc8056eae16e2c0d77",
          "message": "feat(js)!: fix breaking APIs across @moq/obs, @moq/room, @moq/signals, @moq/publish, @moq/watch, and @moq/video (#9921)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-11-29T15:25:20Z",
          "url": "https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77"
        },
        "date": 1795979825194,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 409,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 406,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 173,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 416,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 420,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "dawsinb",
            "username": "dawsinb",
            "email": "58540913+dawsinb@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8d36b4c11acb8c4047c05573764a764ffbd21332",
          "message": "quest: split the multipath protocol into seven prerequisite PRs (#10145)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-12-02T03:21:35Z",
          "url": "https://github.com/moq-dev/moq/commit/8d36b4c11acb8c4047c05573764a764ffbd21332"
        },
        "date": 1796191236415,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 416,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 408,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 174,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 423,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 420,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "moq-bot[bot]",
            "username": "moq-bot[bot]",
            "email": "186640430+moq-bot[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a23ea8cc17f4d3dc7b9ad5fe08c237c139824321",
          "message": "chore: bump quest to v0.34.1 (#10457)\n\nCo-authored-by: moq-bot <moq-bot@users.noreply.github.com>",
          "timestamp": "2026-12-03T07:23:15Z",
          "url": "https://github.com/moq-dev/moq/commit/a23ea8cc17f4d3dc7b9ad5fe08c237c139824321"
        },
        "date": 1796292690833,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 430,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 420,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 182,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 427,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 435,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/delivered_frames",
            "value": 64,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "01c79c6a8a542104b968aef4143107d5c69f6d66",
          "message": "fix(mux): unpadded TS export keeps packed MP2 within its decoder buffer (#10587)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-12-04T15:16:05Z",
          "url": "https://github.com/moq-dev/moq/commit/01c79c6a8a542104b968aef4143107d5c69f6d66"
        },
        "date": 1796406784885,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 436,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 389,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 17,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 447,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 22,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 256,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 227,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 221,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 15,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 448,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 443,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 175,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 10,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 13,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 10,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "20ac31bc1897d39ed8ec8895d76caa45e56df5d0",
          "message": "refactor(net): drop IETF data-stream lapse, split update overflow, and unsolicited-announce check (#10721)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-12-06T15:21:51Z",
          "url": "https://github.com/moq-dev/moq/commit/20ac31bc1897d39ed8ec8895d76caa45e56df5d0"
        },
        "date": 1796580097173,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 749,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 706,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 17,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 734,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 22,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 256,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 343,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 387,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 17,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 768,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 762,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 315,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 11,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 12,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 8,
            "unit": "frames"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "258d32ca57e1939647379e573753f7066bae423f",
          "message": "Bump quest flake input past kixel-ai/quest#1202 (#11050)\n\nCo-authored-by: Claude Sonnet 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-12-07T18:56:28Z",
          "url": "https://github.com/moq-dev/moq/commit/258d32ca57e1939647379e573753f7066bae423f"
        },
        "date": 1796680330162,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 425,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 370,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 16,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 416,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 21,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 256,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 192,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 200,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 14,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 430,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 426,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 131,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 8,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 14,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 9,
            "unit": "frames"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_mean",
            "value": 95.87524293979932,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_min",
            "value": 90.143,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_mean",
            "value": 95.58791734,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_min",
            "value": 95.211786,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_mean",
            "value": 99.76291194323144,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_min",
            "value": 90.849616,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_mean",
            "value": 89.4403736625,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_min",
            "value": 83.963781,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_mean",
            "value": 93.56821547083334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_min",
            "value": 85.094364,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_mean",
            "value": 97.89287017916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_min",
            "value": 90.582908,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_mean",
            "value": 76.04218676041666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_min",
            "value": 69.353503,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_mean",
            "value": 97.42803873333332,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_min",
            "value": 97.428026,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_mean",
            "value": 97.4280424,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_min",
            "value": 97.42804,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_mean",
            "value": 67.15312147666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_min",
            "value": 59.447567,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_mean",
            "value": 79.42735005666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_min",
            "value": 74.732061,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_mean",
            "value": 84.81833021,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_min",
            "value": 80.654545,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_mean",
            "value": 96.80934477926421,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_min",
            "value": 93.096379,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_mean",
            "value": 34.55758123333333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_min",
            "value": 33.826047,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_mean",
            "value": 57.89783343666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_min",
            "value": 56.014187,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_mean",
            "value": 71.44763997666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_min",
            "value": 69.611464,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_mean",
            "value": 97.03902214333334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_min",
            "value": 96.406245,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_mean",
            "value": 23.593436056768557,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_min",
            "value": 13.90774,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_mean",
            "value": 53.48732492307692,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_min",
            "value": 40.352429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_mean",
            "value": 73.94202533039648,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_min",
            "value": 61.105081,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_mean",
            "value": 99.87795304273504,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_min",
            "value": 92.993198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_mean",
            "value": 60.83316089583333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_min",
            "value": 42.435724,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_mean",
            "value": 72.60630438749999,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_min",
            "value": 63.078274,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_mean",
            "value": 79.87441195833334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_min",
            "value": 73.248676,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_mean",
            "value": 91.6368409875,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_min",
            "value": 86.389611,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_mean",
            "value": 52.12378136666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_min",
            "value": 33.461742,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_mean",
            "value": 67.85739357916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_min",
            "value": 55.400198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_mean",
            "value": 78.32771231666668,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_min",
            "value": 70.03088,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_mean",
            "value": 94.77335524166666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_min",
            "value": 89.235429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_mean",
            "value": 61.429640220833335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_min",
            "value": 50.326383,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_mean",
            "value": 77.02761385000001,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_min",
            "value": 68.945779,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_mean",
            "value": 86.49212772916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_min",
            "value": 78.816517,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_mean",
            "value": 98.19209462916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_min",
            "value": 93.508929,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_mean",
            "value": 39.685639003333335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_min",
            "value": 33.52913,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_mean",
            "value": 55.80074805016722,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_min",
            "value": 49.839559,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_mean",
            "value": 66.04433156375839,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_min",
            "value": 60.483671,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_mean",
            "value": 78.22005067474049,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_min",
            "value": 71.345465,
            "unit": "vmaf"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Franz Heinzmann",
            "username": "Frando",
            "email": "frando@unbiskant.org"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f8ebcf0d21567e8afb744f8046141c1321668827",
          "message": "fix(moq-video): VideoToolbox returns pictures in presentation order (#9535)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\nCo-authored-by: Luke Curley <kixelated@gmail.com>",
          "timestamp": "2026-12-08T18:51:49Z",
          "url": "https://github.com/moq-dev/moq/commit/f8ebcf0d21567e8afb744f8046141c1321668827"
        },
        "date": 1796763277527,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 444,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 386,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 16,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 445,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 21,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 256,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 208,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 227,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 17,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 448,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 438,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 126,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 6,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 13,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 9,
            "unit": "frames"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_mean",
            "value": 95.87524293979932,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_min",
            "value": 90.143,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_mean",
            "value": 95.58791734,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_min",
            "value": 95.211786,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_mean",
            "value": 99.76291194323144,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_min",
            "value": 90.849616,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_mean",
            "value": 89.4403736625,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_min",
            "value": 83.963781,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_mean",
            "value": 93.56821547083334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_min",
            "value": 85.094364,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_mean",
            "value": 97.89287017916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_min",
            "value": 90.582908,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_mean",
            "value": 76.04218676041666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_min",
            "value": 69.353503,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_mean",
            "value": 97.42803873333332,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_min",
            "value": 97.428026,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_mean",
            "value": 97.4280424,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_min",
            "value": 97.42804,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_mean",
            "value": 67.15312147666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_min",
            "value": 59.447567,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_mean",
            "value": 79.42735005666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_min",
            "value": 74.732061,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_mean",
            "value": 84.81833021,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_min",
            "value": 80.654545,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_mean",
            "value": 96.80934477926421,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_min",
            "value": 93.096379,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_mean",
            "value": 34.55758123333333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_min",
            "value": 33.826047,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_mean",
            "value": 57.89783343666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_min",
            "value": 56.014187,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_mean",
            "value": 71.44763997666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_min",
            "value": 69.611464,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_mean",
            "value": 97.03902214333334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_min",
            "value": 96.406245,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_mean",
            "value": 23.593436056768557,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_min",
            "value": 13.90774,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_mean",
            "value": 53.48732492307692,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_min",
            "value": 40.352429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_mean",
            "value": 73.94202533039648,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_min",
            "value": 61.105081,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_mean",
            "value": 99.87795304273504,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_min",
            "value": 92.993198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_mean",
            "value": 60.83316089583333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_min",
            "value": 42.435724,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_mean",
            "value": 72.60630438749999,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_min",
            "value": 63.078274,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_mean",
            "value": 79.87441195833334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_min",
            "value": 73.248676,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_mean",
            "value": 91.6368409875,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_min",
            "value": 86.389611,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_mean",
            "value": 52.12378136666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_min",
            "value": 33.461742,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_mean",
            "value": 67.85739357916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_min",
            "value": 55.400198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_mean",
            "value": 78.32771231666668,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_min",
            "value": 70.03088,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_mean",
            "value": 94.77335524166666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_min",
            "value": 89.235429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_mean",
            "value": 61.429640220833335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_min",
            "value": 50.326383,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_mean",
            "value": 77.02761385000001,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_min",
            "value": 68.945779,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_mean",
            "value": 86.49212772916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_min",
            "value": 78.816517,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_mean",
            "value": 98.19209462916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_min",
            "value": 93.508929,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_mean",
            "value": 39.685639003333335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_min",
            "value": 33.52913,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_mean",
            "value": 55.80074805016722,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_min",
            "value": 49.839559,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_mean",
            "value": 66.04433156375839,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_min",
            "value": 60.483671,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_mean",
            "value": 78.22005067474049,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_min",
            "value": 71.345465,
            "unit": "vmaf"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "dd4ff9afa2b7d8401995fdde0eeb15b91ad9bc96",
          "message": "fix(net): suppress dominated lite-06 transit claims and batch own revisions (#11221)",
          "timestamp": "2026-12-09T19:17:45Z",
          "url": "https://github.com/moq-dev/moq/commit/dd4ff9afa2b7d8401995fdde0eeb15b91ad9bc96"
        },
        "date": 1796858006192,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_mean",
            "value": 95.87524293979932,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_min",
            "value": 90.143,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_mean",
            "value": 95.58791734,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_min",
            "value": 95.211786,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_mean",
            "value": 99.76291194323144,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_min",
            "value": 90.849616,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_mean",
            "value": 89.4403736625,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_min",
            "value": 83.963781,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_mean",
            "value": 93.56821547083334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_min",
            "value": 85.094364,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_mean",
            "value": 97.89287017916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_min",
            "value": 90.582908,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_mean",
            "value": 76.04218676041666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_min",
            "value": 69.353503,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_mean",
            "value": 97.42803873333332,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_min",
            "value": 97.428026,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_mean",
            "value": 97.4280424,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_min",
            "value": 97.42804,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_mean",
            "value": 67.15312147666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_min",
            "value": 59.447567,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_mean",
            "value": 79.42735005666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_min",
            "value": 74.732061,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_mean",
            "value": 84.81833021,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_min",
            "value": 80.654545,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_mean",
            "value": 96.80934477926421,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_min",
            "value": 93.096379,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_mean",
            "value": 34.55758123333333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_min",
            "value": 33.826047,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_mean",
            "value": 57.89783343666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_min",
            "value": 56.014187,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_mean",
            "value": 71.44763997666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_min",
            "value": 69.611464,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_mean",
            "value": 97.03902214333334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_min",
            "value": 96.406245,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_mean",
            "value": 23.593436056768557,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_min",
            "value": 13.90774,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_mean",
            "value": 53.48732492307692,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_min",
            "value": 40.352429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_mean",
            "value": 73.94202533039648,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_min",
            "value": 61.105081,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_mean",
            "value": 99.87795304273504,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_min",
            "value": 92.993198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_mean",
            "value": 60.83316089583333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_min",
            "value": 42.435724,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_mean",
            "value": 72.60630438749999,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_min",
            "value": 63.078274,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_mean",
            "value": 79.87441195833334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_min",
            "value": 73.248676,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_mean",
            "value": 91.6368409875,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_min",
            "value": 86.389611,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_mean",
            "value": 52.12378136666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_min",
            "value": 33.461742,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_mean",
            "value": 67.85739357916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_min",
            "value": 55.400198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_mean",
            "value": 78.32771231666668,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_min",
            "value": 70.03088,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_mean",
            "value": 94.77335524166666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_min",
            "value": 89.235429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_mean",
            "value": 61.429640220833335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_min",
            "value": 50.326383,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_mean",
            "value": 77.02761385000001,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_min",
            "value": 68.945779,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_mean",
            "value": 86.49212772916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_min",
            "value": 78.816517,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_mean",
            "value": 98.19209462916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_min",
            "value": 93.508929,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_mean",
            "value": 39.685639003333335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_min",
            "value": 33.52913,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_mean",
            "value": 55.80074805016722,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_min",
            "value": 49.839559,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_mean",
            "value": 66.04433156375839,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_min",
            "value": 60.483671,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_mean",
            "value": 78.22005067474049,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_min",
            "value": 71.345465,
            "unit": "vmaf"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3e7b3b10b334c9c48fdb8b59d7d846ccfd4c89c3",
          "message": "perf(ci): cut just check Rust CPU via lane serialization, explicit lint-targets, CI_STRICT gating, and memo_key (#11259)",
          "timestamp": "2026-12-10T22:30:41Z",
          "url": "https://github.com/moq-dev/moq/commit/3e7b3b10b334c9c48fdb8b59d7d846ccfd4c89c3"
        },
        "date": 1796950717409,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 419,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=default/streams=16/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 370,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 17,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=1/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 409,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 21,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=streams/streams=256/frame=262144/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 256,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 202,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16384,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=16384/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 190,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 17,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=frame/streams=16/frame=4194304/window_mib=4/stream_window=finite/reader=ordered/delivered_frames",
            "value": 16,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 413,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=8/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 417,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 1024,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/mib_per_s",
            "value": 20,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=window/streams=16/frame=262144/window_mib=32/stream_window=finite/reader=ordered/delivered_frames",
            "value": 64,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 132,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 8,
            "unit": "frames"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/mib_per_s",
            "value": 14,
            "unit": "MiB/s"
          },
          {
            "name": "bench-rust-test/rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=bufferbloat/axis=follow/streams=16/frame=4194304/window_mib=4/stream_window=follow/reader=ordered/delivered_frames",
            "value": 9,
            "unit": "frames"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_mean",
            "value": 95.87524293979932,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_min",
            "value": 90.143,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_mean",
            "value": 95.58791734,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_min",
            "value": 95.211786,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_mean",
            "value": 99.76291194323144,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_min",
            "value": 90.849616,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_mean",
            "value": 89.4403736625,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_min",
            "value": 83.963781,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_mean",
            "value": 93.56821547083334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_min",
            "value": 85.094364,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_mean",
            "value": 97.89287017916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_min",
            "value": 90.582908,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_mean",
            "value": 76.04218676041666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_min",
            "value": 69.353503,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_mean",
            "value": 97.42803873333332,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_min",
            "value": 97.428026,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_mean",
            "value": 97.4280424,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_min",
            "value": 97.42804,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_mean",
            "value": 67.15312147666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_min",
            "value": 59.447567,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_mean",
            "value": 79.42735005666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_min",
            "value": 74.732061,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_mean",
            "value": 84.81833021,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_min",
            "value": 80.654545,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_mean",
            "value": 96.80934477926421,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_min",
            "value": 93.096379,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_mean",
            "value": 34.55758123333333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_min",
            "value": 33.826047,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_mean",
            "value": 57.89783343666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_min",
            "value": 56.014187,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_mean",
            "value": 71.44763997666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_min",
            "value": 69.611464,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_mean",
            "value": 97.03902214333334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_min",
            "value": 96.406245,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_mean",
            "value": 23.593436056768557,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_min",
            "value": 13.90774,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_mean",
            "value": 53.48732492307692,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_min",
            "value": 40.352429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_mean",
            "value": 73.94202533039648,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_min",
            "value": 61.105081,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_mean",
            "value": 99.87795304273504,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_min",
            "value": 92.993198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_mean",
            "value": 60.83316089583333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_min",
            "value": 42.435724,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_mean",
            "value": 72.60630438749999,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_min",
            "value": 63.078274,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_mean",
            "value": 79.87441195833334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_min",
            "value": 73.248676,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_mean",
            "value": 91.6368409875,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_min",
            "value": 86.389611,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_mean",
            "value": 52.12378136666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_min",
            "value": 33.461742,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_mean",
            "value": 67.85739357916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_min",
            "value": 55.400198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_mean",
            "value": 78.32771231666668,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_min",
            "value": 70.03088,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_mean",
            "value": 94.77335524166666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_min",
            "value": 89.235429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_mean",
            "value": 61.429640220833335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_min",
            "value": 50.326383,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_mean",
            "value": 77.02761385000001,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_min",
            "value": 68.945779,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_mean",
            "value": 86.49212772916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_min",
            "value": 78.816517,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_mean",
            "value": 98.19209462916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_min",
            "value": 93.508929,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_mean",
            "value": 39.685639003333335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_min",
            "value": 33.52913,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_mean",
            "value": 55.80074805016722,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_min",
            "value": 49.839559,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_mean",
            "value": 66.04433156375839,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_min",
            "value": 60.483671,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_mean",
            "value": 78.22005067474049,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_min",
            "value": 71.345465,
            "unit": "vmaf"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "dawsinb",
            "username": "dawsinb",
            "email": "58540913+dawsinb@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d84d8960b2af6416fa5727fa2780cf976f011231",
          "message": "quest: plan the moqsink failed-first-connect ERROR flake (#11370)\n\nCo-authored-by: Claude Opus 5.5 <noreply@anthropic.com>",
          "timestamp": "2026-12-11T23:48:11Z",
          "url": "https://github.com/moq-dev/moq/commit/d84d8960b2af6416fa5727fa2780cf976f011231"
        },
        "date": 1797038678907,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_mean",
            "value": 95.87524293979932,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_min",
            "value": 90.143,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_mean",
            "value": 95.58791734,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_min",
            "value": 95.211786,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_mean",
            "value": 99.76291194323144,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_min",
            "value": 90.849616,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_mean",
            "value": 89.4403736625,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_min",
            "value": 83.963781,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_mean",
            "value": 93.56821547083334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_min",
            "value": 85.094364,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_mean",
            "value": 97.89287017916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_min",
            "value": 90.582908,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_mean",
            "value": 76.04218676041666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_min",
            "value": 69.353503,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_mean",
            "value": 97.42803873333332,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_min",
            "value": 97.428026,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_mean",
            "value": 97.4280424,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_min",
            "value": 97.42804,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_mean",
            "value": 67.15312147666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_min",
            "value": 59.447567,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_mean",
            "value": 79.42735005666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_min",
            "value": 74.732061,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_mean",
            "value": 84.81833021,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_min",
            "value": 80.654545,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_mean",
            "value": 96.80934477926421,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_min",
            "value": 93.096379,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_mean",
            "value": 34.55758123333333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_min",
            "value": 33.826047,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_mean",
            "value": 57.89783343666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_min",
            "value": 56.014187,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_mean",
            "value": 71.44763997666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_min",
            "value": 69.611464,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_mean",
            "value": 97.03902214333334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_min",
            "value": 96.406245,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_mean",
            "value": 23.593436056768557,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_min",
            "value": 13.90774,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_mean",
            "value": 53.48732492307692,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_min",
            "value": 40.352429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_mean",
            "value": 73.94202533039648,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_min",
            "value": 61.105081,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_mean",
            "value": 99.87795304273504,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_min",
            "value": 92.993198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_mean",
            "value": 60.83316089583333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_min",
            "value": 42.435724,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_mean",
            "value": 72.60630438749999,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_min",
            "value": 63.078274,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_mean",
            "value": 79.87441195833334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_min",
            "value": 73.248676,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_mean",
            "value": 91.6368409875,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_min",
            "value": 86.389611,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_mean",
            "value": 52.12378136666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_min",
            "value": 33.461742,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_mean",
            "value": 67.85739357916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_min",
            "value": 55.400198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_mean",
            "value": 78.32771231666668,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_min",
            "value": 70.03088,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_mean",
            "value": 94.77335524166666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_min",
            "value": 89.235429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_mean",
            "value": 61.429640220833335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_min",
            "value": 50.326383,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_mean",
            "value": 77.02761385000001,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_min",
            "value": 68.945779,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_mean",
            "value": 86.49212772916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_min",
            "value": 78.816517,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_mean",
            "value": 98.19209462916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_min",
            "value": 93.508929,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_mean",
            "value": 39.685639003333335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_min",
            "value": 33.52913,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_mean",
            "value": 55.80074805016722,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_min",
            "value": 49.839559,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_mean",
            "value": 66.04433156375839,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_min",
            "value": 60.483671,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_mean",
            "value": 78.22005067474049,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_min",
            "value": 71.345465,
            "unit": "vmaf"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Luke Curley",
            "username": "kixelated",
            "email": "kixelated@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c75d6e17d43e51429c156193c9ec5fef347131b1",
          "message": "quest: plan independent announcement watches and metered egress checks (#11429)",
          "timestamp": "2026-12-12T21:55:29Z",
          "url": "https://github.com/moq-dev/moq/commit/c75d6e17d43e51429c156193c9ec5fef347131b1"
        },
        "date": 1797119918975,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/constant/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_mean",
            "value": 95.87524293979932,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/fade/vmaf_min",
            "value": 90.143,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_mean",
            "value": 95.58791734,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/screen/vmaf_min",
            "value": 95.211786,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_mean",
            "value": 99.76291194323144,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-credits/vmaf_min",
            "value": 90.849616,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_mean",
            "value": 89.4403736625,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-dissolve/vmaf_min",
            "value": 83.963781,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_mean",
            "value": 93.56821547083334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-face/vmaf_min",
            "value": 85.094364,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_mean",
            "value": 97.89287017916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/sintel-fight/vmaf_min",
            "value": 90.582908,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_mean",
            "value": 76.04218676041666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/encode/openh264/zoom/vmaf_min",
            "value": 69.353503,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_mean",
            "value": 97.42803873333332,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/240p/vmaf_min",
            "value": 97.428026,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/360p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_mean",
            "value": 97.4280424,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/480p/vmaf_min",
            "value": 97.42804,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_mean",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/constant/720p/vmaf_min",
            "value": 97.428043,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_mean",
            "value": 67.15312147666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/240p/vmaf_min",
            "value": 59.447567,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_mean",
            "value": 79.42735005666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/360p/vmaf_min",
            "value": 74.732061,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_mean",
            "value": 84.81833021,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/480p/vmaf_min",
            "value": 80.654545,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_mean",
            "value": 96.80934477926421,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/fade/720p/vmaf_min",
            "value": 93.096379,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_mean",
            "value": 34.55758123333333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/240p/vmaf_min",
            "value": 33.826047,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_mean",
            "value": 57.89783343666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/360p/vmaf_min",
            "value": 56.014187,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_mean",
            "value": 71.44763997666666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/480p/vmaf_min",
            "value": 69.611464,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_mean",
            "value": 97.03902214333334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/screen/720p/vmaf_min",
            "value": 96.406245,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_mean",
            "value": 23.593436056768557,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/240p/vmaf_min",
            "value": 13.90774,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_mean",
            "value": 53.48732492307692,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/360p/vmaf_min",
            "value": 40.352429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_mean",
            "value": 73.94202533039648,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/480p/vmaf_min",
            "value": 61.105081,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_mean",
            "value": 99.87795304273504,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-credits/720p/vmaf_min",
            "value": 92.993198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_mean",
            "value": 60.83316089583333,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/240p/vmaf_min",
            "value": 42.435724,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_mean",
            "value": 72.60630438749999,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/360p/vmaf_min",
            "value": 63.078274,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_mean",
            "value": 79.87441195833334,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/480p/vmaf_min",
            "value": 73.248676,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_mean",
            "value": 91.6368409875,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-dissolve/720p/vmaf_min",
            "value": 86.389611,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_mean",
            "value": 52.12378136666667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/240p/vmaf_min",
            "value": 33.461742,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_mean",
            "value": 67.85739357916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/360p/vmaf_min",
            "value": 55.400198,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_mean",
            "value": 78.32771231666668,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/480p/vmaf_min",
            "value": 70.03088,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_mean",
            "value": 94.77335524166666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-face/720p/vmaf_min",
            "value": 89.235429,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_mean",
            "value": 61.429640220833335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/240p/vmaf_min",
            "value": 50.326383,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_mean",
            "value": 77.02761385000001,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/360p/vmaf_min",
            "value": 68.945779,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_mean",
            "value": 86.49212772916667,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/480p/vmaf_min",
            "value": 78.816517,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_mean",
            "value": 98.19209462916666,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/sintel-fight/720p/vmaf_min",
            "value": 93.508929,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_mean",
            "value": 39.685639003333335,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/240p/vmaf_min",
            "value": 33.52913,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_mean",
            "value": 55.80074805016722,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/360p/vmaf_min",
            "value": 49.839559,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_mean",
            "value": 66.04433156375839,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/480p/vmaf_min",
            "value": 60.483671,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_mean",
            "value": 78.22005067474049,
            "unit": "vmaf"
          },
          {
            "name": "bench-video-quality/video-quality/transcode/openh264/zoom/720p/vmaf_min",
            "value": 71.345465,
            "unit": "vmaf"
          }
        ]
      }
    ]
  }
}