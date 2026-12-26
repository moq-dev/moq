---
title: moq auth
description: Generate keys, sign and verify JWTs, and serve relay authentication
---

# moq auth

```bash
moq auth generate --algorithm ES384 --out private.jwk --public public.jwk
moq auth public --key private.jwk --out public.jwk
moq auth sign --key private.jwk --root rooms/123 --publish alice.hang --subscribe '' > alice.jwt
moq auth verify --key public.jwk --in alice.jwt
moq auth serve --listen 127.0.0.1:4440 --key-dir keys/ --public-subscribe anon
moq auth sessions --internal-url http://127.0.0.1:9101
moq auth revalidate --internal-url http://127.0.0.1:9101 --prefix demo
```

See [Authentication](/bin/relay/auth).

On `moq-lite-07` (the default), an explicit `import` or `transcode` publish outside the session grant exits non-zero and names the broadcast. Optional viewer feedback from `play --echo` or `export --echo` logs a warning and keeps the operation running when its feedback publish is uncovered.
