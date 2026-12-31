# Changelog

All notable changes to the Octopus API Gateway project will be documented in this file.

## [Unreleased]

### Changed

- The image's `latest` tag follows releases again. It moved from 0.4.1 to 0.7.0 on 2026-12-22, although the 0.5.0 notes said it would not move again. It was still what `docker pull ghcr.io/xraph/octopus` fetched, and 0.4.1 lacks the security fixes since. From now on each release moves it, except pre-releases and patches to an older minor line.

  What to check: if you pull `latest`, your next pull goes from 0.4.1 to 0.7.0, with the breaking changes of every release between them. Name `0.4.1` to stay where you are, or read the notes below from 0.5.0 on before you pull.
- When the circuit breaker of every instance of an upstream is open, clients get `503` instead of `502`.

### Fixed

- An instance whose circuit breaker was open went on being picked by the load balancer, and each request it was picked for failed with `502` although other instances could have served it. With two instances that was half of the requests under `round_robin`, `weighted_round_robin` and `random`, and all of them under `least_connections` and `ip_hash` when the broken instance was listed first. The load balancer now passes over such instances, and asks another one when a circuit opens or runs out of test requests between the choice and the sending. WebSockets, SSE and gRPC pass over them while the circuit is open; they do not count towards the breaker, so once its 30 seconds are over they go there again even if the instance is still broken, until ordinary requests have opened the circuit again.
- A circuit breaker that let its test requests through and saw them fail stayed half-open and refused the instance for good, until the gateway was restarted. It now opens again and tests the instance after the next timeout. Test requests whose client left before the answer had the same effect; they are now given back.

  With the built-in settings, 5 test requests are let through at a time (it was 6). The circuit closes at the third success and opens at the third failure, without waiting for the others, so one slow request cannot hold it up.

### Added

- `HttpProxy::admit` and the `*_admitted` methods, `HttpProxy::is_available`, `Router::select_admitted_instance` and `select_ranked_instance`, and `CircuitBreaker::try_acquire` and `is_available`, for code that picks instances itself. The existing methods stay, and still fail with `CircuitBreakerOpen` when the instance they are given refuses.

  What to check if you use the crates directly:
  - `CircuitBreaker::allow_request` admits exactly `half_open_max_requests` on a half-open circuit, one fewer than before.
  - A half-open circuit opens again once the share of its test requests that failed reaches `failure_threshold`, whatever `min_requests` is. With a `min_requests` below `half_open_max_requests` it could open at an earlier failure, or a later one.
  - The `HttpProxy` methods no longer count a request that was sent before the circuit last changed its state.

## [0.7.0] - 2026-12-22

Upgrade if you use Octopus for authentication. WebSocket, SSE and gRPC requests skipped it in every earlier version, routes that require a role, scope or rule let callers without a token through when `auth.global_enforce` was off, and the cache of sign-ins could take one caller for another.

Four things to check first, each explained below:

- Streaming routes that are meant to be public need `skip_auth: true` when `auth.global_enforce` is on.
- Rhai authorization rules take effect for the first time. A `deny` rule copied from the example configs must be inverted.
- OPA and AuthZEN policies now receive the claims of JWT and OIDC tokens, and can decide differently.
- Custom middleware that reads request bodies, the default, now reads gRPC requests into memory.

### Security

- The cache of successful sign-ins (`auth.token_cache_ttl`, 60 seconds by default) could take one caller for another. It went by the `Authorization` header, or by the client certificate's name when there was none, whatever the provider had checked. Within that time after a valid request:
  - With an `api_key` provider, or a `jwt`, `oidc` or `introspection` provider with a `header_name` of its own, a request with the same `Authorization` header (or the same certificate name and no `Authorization`) was accepted as the first caller with another key or token, a wrong one, or none.
  - With an `mtls` provider, a request with the same `Authorization` header was accepted under the first caller's certificate name, without a certificate too.
  - With a convention provider, a token that one tenant's identity service had accepted was accepted on the hosts of other tenants.
  - With a `forward_auth` provider, the answer for one URL and method was reused for all others with the same `Authorization` header.
  - A token for one provider could be passed to another whose name is the start of the first one's name.

  Each provider now names everything its answer depends on, and a sign-in is reused only when all of it is equal. `api_key` and `mtls` sign-ins are no longer cached. There is nothing to configure; a `forward_auth` service gets more requests, since it is asked about each URL.
- A route with `require_roles`, `require_scopes` or `authz_rule` now refuses a request without credentials (`401`) when `auth.global_enforce` is off. Until now the requirement was only checked for callers that sent a token: with `require_roles: [admin]`, a wrong token got `401`, a valid one without the role `403`, and no token at all reached the upstream. With `global_enforce: true` such requests were already refused.
- The identity headers (`auth.principal_header`, `roles_header` and `scopes_header`; `X-Auth-Principal`, `X-Auth-Roles` and `X-Auth-Scopes` by default) are removed from every incoming request before authentication, on `OPTIONS`, `skip_paths` and `skip_auth` routes too. A client could send its own: they reached the upstream unchanged on requests without a principal, and a principal without roles or scopes kept whatever the client had put in those two. Spellings with `_` for `-` are removed as well, since CGI and WSGI upstreams read both as the same header.

  What to check when upgrading, for both:
  - A route that has role, scope or rule requirements and was meant to be open to anonymous callers needs `skip_auth: true`, which turns the requirements off too.
  - If such a route has neither an `auth_provider` nor an `auth.default_provider`, nobody can meet its requirements and it answers `500 configuration_error`, as it does with `global_enforce`.
  - Naming an `auth_provider` on a route does not by itself require a token, as before. Use `global_enforce`, or a role, scope or rule.
  - If a proxy in front of Octopus sets these headers for your upstreams, use other names for one of the two.
  - A gateway with no `auth_providers` and without `global_enforce` runs no authentication layer. As before, it checks no route requirements and passes these headers on.
- `principal.attributes` holds the claims of the token for callers of `jwt` and `oidc` providers. It was always empty for them; only `introspection` filled it. An OPA or AuthZEN policy meant to refuse callers by a claim, such as `suspended`, never saw it there and let them through. All claims of the verified token are there, with their JSON type, including `iss`, `aud` and `exp`. `forward_auth` and `mtls` callers still have no attributes.

  What to check when upgrading:
  - OPA receives every claim in `input.principal.attributes`, AuthZEN in `subject.properties` (where the gateway's own `name`, `roles` and `scopes` win over claims of the same name). A policy that reads those fields can decide differently. Both already received the token itself, in the request headers, so they can learn nothing new from this, but claims with personal data may now show up in their decision logs.
  - Rhai rules can use the claims too, as in `principal.attributes.level >= 3`.
- WebSocket upgrades, SSE requests and gRPC calls skipped authentication. The gateway sent them to the upstream before it looked up the route's auth settings and ran the middleware chain, so token checks, role, scope and policy rules, per-route rate limits, script plugins and the Host/SNI check never saw them. Adding `Accept: text/event-stream`, or `Upgrade: websocket`, or a `Content-Type` of `application/grpc` to a request was enough to reach a protected route with no token. All three now pass the same checks as any other request before the upstream is contacted, and still stream. Every earlier version that proxies these requests is affected; upstreams that check tokens themselves were still protected by that check.

  What to check when upgrading:
  - With `auth.global_enforce`, a streaming route now needs a valid token (without it, only a wrong token is refused, as on other routes). Set `skip_auth: true` on the ones that are meant to be public.
  - Browsers cannot set headers on an `EventSource` or a `WebSocket`. The `api_key` provider can read its key from the URL (`query_param`); the `jwt`, `oidc` and `introspection` providers read a header only, so browser clients of those need `fetch` for SSE, or a route whose upstream does the check.
  - Refusals are plain HTTP responses (`401`, `403`, `429`, `421`), for gRPC too, where clients map them to a gRPC status.
- Only a `GET` can open a WebSocket. An `Upgrade: websocket` header on another method was accepted and opened a socket to the upstream, including on `OPTIONS`, which authentication lets through for CORS preflights. It is now ignored.
- A response to an `Accept: text/event-stream` request (or a gRPC call) that is not an event stream (or gRPC) is handled as on any other request, so middleware that rewrites or compresses bodies sees it.

### Added

- `octopus_core::middleware::LiveBody`, a response extension that marks an event stream or a gRPC response. Its body is never read into memory; compression, caching and deduplication pass such a response on untouched, and custom middleware that uses response bodies should do the same.
- `octopus_core::middleware::WebSocketRequest`, a request extension that marks a WebSocket upgrade. The GraphQL layer uses it to let subscription sockets through on its endpoint.

### Changed

- Sign-ins from a custom `AuthProviderInstance` are no longer cached unless it implements the new `cache_key`.
- A middleware whose `needs_request_body` returns `true` (the default for custom middleware) now sees SSE and gRPC request bodies. For gRPC this reads the whole request into memory, up to `max_body_size`, so bidirectional calls need every middleware in the chain to return `false`. All middleware that `octopus serve` enables does, apart from the GraphQL layer on its own endpoint.
- `least_connections` now balances by the requests each instance is serving. An instance's connection count was kept on a copy that the balancer never saw, and only SSE streams and WebSockets raised it, so every instance always showed 0 and every request went to the first healthy one. HTTP and gRPC requests, SSE streams and WebSockets now all count, from the moment the instance is picked until the response body ends or is dropped, or the socket closes. A request the proxy retries counts once, and a response the gateway reads into memory stops counting when it has been read. Between instances with equal counts the first one still wins, so a gateway that serves one request at a time keeps using it.
- `active_connections` on an upstream instance in the admin API now shows those requests, for the same reason. It was always 0.
- When a shutdown stops accepting, open connections finish the response in progress and then close, where they used to take further requests until the process exited. HTTP/2 clients get a `GOAWAY`. HTTP/3 connections still take requests until the end.
- `octopus_runtime::handler::Body` streams through a new `StreamedBody` type in place of hyper's `Incoming`.
- The per-route and distributed rate limiters no longer ask for request and response bodies, which had turned body streaming off for every route once any route set a `rate_limit`.

### Removed

- `RequestHandler::set_cors` and `Cors::apply_to_response`. Streamed responses get their CORS headers from the CORS middleware in the chain, like every other response.

### Fixed

- The `octopus_active_connections` metric, also shown on the admin dashboard, crept up and never came back down. It was not lowered when a client disconnected before the upstream answered, or when a convention route could not work out an upstream from the request's host. As before, it counts ordinary HTTP requests until the upstream answers.
- A graceful shutdown always took the full `gateway.shutdown_timeout` once the gateway had served any request, because it waited for the total number of requests ever handled to reach 0. It now waits for the requests in flight, and an idle gateway stops at once. A request is in flight until its response has been sent, so downloads, SSE streams and gRPC calls count while they are open and WebSockets count until they close: a gateway with streams that never end still takes the full timeout, then cuts them off and logs how many there were. After the last request, connections get up to 5 seconds (1 second for HTTP/3), within the timeout, to write out what is left and close. The request total in the admin API is unchanged; the new count is `RequestHandler::in_flight_requests`.
- Every SSE request left a task running in the gateway until it restarted, so memory grew with the number of SSE requests served. The task woke every 30 seconds to see whether the gateway's count of open streams had reached 0, and nothing ever lowered that count. Both are gone: a stream is now counted while its response body is open, and stops counting when the stream ends, the client disconnects or a middleware discards the response.
- SSE requests on a route with an `https` `upstream_origin` failed, because that path had a plain HTTP client. They now use TLS, honour `tls_verify`, and send the origin's own address as `Host`, like other requests.
- The query string of a WebSocket upgrade was dropped, so the upstream never saw it. It is now passed on, and left out of the gateway's logs since it can carry a token.
- An HTTP/3 client that disconnected during a silent response, such as an event stream between events, was noticed only when the upstream next sent something. The response, and the upstream connection behind it, is now dropped when the QUIC connection closes. Cancelling a single request on a connection that stays open is still noticed at the next write.
- Rhai authorization rules (a route's `authz_rule`, and `auth.authz.global_rules`) work. Every rule, even `true`, was refused with `Expression exceeds maximum complexity`, so a valid caller got `403` on every route with an `authz_rule`, and on every route that needs a token once a Rhai global rule was set. The gateway put its helper functions in front of each rule, and those broke the limit meant for the rule. `has_role`, `has_scope`, `has_any_role` and `has_all_roles` are now built in.

  **Rules that never took effect now do.** Requests that all got `403` are now decided by the rule as written, so read your rules before upgrading:
  - `action: deny` on a global rule refuses the request when the expression is **true**, as in `request.path == "/internal"`. The documentation described it both ways, and the rules in `config.security.example.yaml` and `config.production.example.yaml` were written the other way around: one copied from there, such as `!principal.attributes.contains("suspended")` with `action: deny`, refuses everyone who is not suspended and lets suspended users through. The examples are now inverted. If you copied a rule from them, invert yours too: drop the `!`, or drop the `action: deny`.
  - A rule that cannot be evaluated refuses the request, with either action. Rhai rules have no clock (`timestamp()`) and no request headers; two rules in `config.security.example.yaml` used them and have been replaced. A field that does not exist is an error too: read an attribute that only some callers have with `principal.attributes.get("x")`.
  - `action` does not change the decision of an external engine. As before, when OPA or AuthZEN decides a global rule, a refusal is a refusal for both actions.
  - With `engine: opa` or `both` and an `opa` block, global rules without an `engine` of their own go to OPA, as before. Set `engine: rhai` on the ones meant for Rhai.
- `principal.attributes` in Rhai rules keeps the JSON type of each claim, so `email_verified == true` and `level >= 3` work. Everything but strings was turned into text.
- Rhai rules can build arrays and maps of at most 10,000 elements. Without a limit, a rule that doubles an array could use up the gateway's memory before it reached the limit on operations. The limit of 4096 bytes on strings does not count the text in `principal`, so long claims do not make a rule fail.
- The JSON schema in `schema/` accepts `engine` on a global rule and gives the default of `action` as `allow`, which is what the gateway uses.
- The Docker commands in the README and the docs named the image `ghcr.io/xraph/octopus:0.6.0`, which was never published, so pulling it failed. They name this release now.

## [0.6.3] - 2026-12-09

### Fixed

- Streamed responses had no CORS headers. SSE and gRPC-web requests are proxied before the middleware chain runs, and the CORS layer lives in that chain, so a browser refused every streamed response from another origin (an `EventSource` or a `fetch` with `Accept: text/event-stream`) while ordinary JSON requests through the same route worked. The handler now applies the same CORS policy to those responses: the route's override when it has one, the virtual gateway's for an unmatched host, otherwise the global `cors` policy. WebSocket upgrades are unchanged, since browsers do not apply CORS to them.
- A gateway taking FARP push registrations held far more memory than its routes need, and more after every service restart. With four forge services pushing about 1,800 routes, a fresh gateway at 3 MiB grew to 382 MiB after one round of registrations and 662 MiB after 24, in the release image on glibc; it now settles near 95 MiB. Three causes:
  - Every pushed manifest was also copied into the farp crate's in-memory registry, keyed by instance id, and never removed: a restarted service registers under a new id, and deregistration deleted ids that were never stored (`<service>-<version>`, `<instance>-deregister`). Re-registering now drops the replaced instance and deregistration deletes the real id, so the copy holds one manifest per service.
  - Every route path with a parameter or wildcard compiled its own Unicode `regex`, about 47 KiB once built and several times that while building, about 60 MiB for this route set. Paths are now matched segment by segment, with the same results as the regex (a test compares the two).
  - Every push re-merged the `OpenAPI` and `AsyncAPI` documents of every registered service, about 200 MiB of short-lived allocations per push for these services, which glibc kept as resident memory. Pushes and discovery now only record the schemas; the merge runs when `/farp/openapi.json` (or another federated schema) is next read, so a burst of registrations costs at most one merge and none until someone reads the result. The merge also no longer clones each document an extra time. `POST /farp/federate` still merges at once.

## [0.6.2] - 2026-12-08

### Fixed

- The 0.6.1 image did not start: `octopus` exited with `GLIBC_2.38 not found` on both `linux/amd64` and `linux/arm64`. The builder had moved to `rust:1.95-slim`, which is Debian trixie, while the runtime stage is `debian:bookworm-slim` (glibc 2.36). The builder is now pinned to `rust:1.95-slim-bookworm`, and the image build runs `octopus --version` on the runtime base, so a binary that cannot load there fails the build instead of the deploy.

## [0.6.1] - 2026-12-08

0.6.0 was tagged but never published: its Apple Silicon macOS build could not get a runner, so the release published nothing. 0.6.1 carries everything listed under 0.6.0, plus the changes below.

### Changed

- `kube` 4.2 → 5.3 and `k8s-openapi` 0.28 → 0.29. The minimum supported Rust version is now 1.95, which `kube` 5.1 and later require, and the image builds on `rust:1.95`. (`kube` 5.0 still built on 1.89 but lacks the RUSTSEC-2026-0600 fix, first in 5.2.)
- Kubernetes API types are now generated for Kubernetes 1.33 (`k8s-openapi` feature `v1_33`, previously `v1_32`); 0.29 supports 1.33 to 1.37. The CRDs are unchanged.
- Request trailers are forwarded to the upstream. The `Trailer` header is no longer removed as hop-by-hop (it is end-to-end, RFC 9110 section 6.6.2); a request that declares trailers goes upstream chunked so hyper writes the declared fields, and is streamed rather than buffered whatever its size (so it is not retried). Undeclared trailers can't be carried over HTTP/1.1 and are dropped. HTTP/3 request trailers now come through the listener.

### Fixed

- The release build for `aarch64-apple-darwin` runs on the Intel macOS runner (`macos-15-intel`) and cross-compiles. dist's default runner for it, `macos-14`, has been retired, and the arm64 macOS runners that replace it were going unacquired for lack of capacity; either way the job was cancelled and the release published nothing.
- An HTTP/3 request body dropped before its end could panic in h3-quinn, whose `stop_sending` unwraps a stream that a pending read has taken, and h3 can start such a read while still returning buffered data. The request then failed with `502` or no response. The body no longer calls `stop_sending`; dropping it drops quinn's receive stream, which sends `STOP_SENDING` for the unread data itself.

## [0.6.0] - 2026-12-08

Services on farp 1.3.x (forge `extensions/discovery` 1.15 and later) can push-register again, their routes follow them across restarts without heartbeats, and `octopus serve` picks up edits to its config file.

Request bodies now stream to the upstream instead of being read into memory first, so an upload of any size passes through the gateway with bounded memory. A 5 GiB `max_body_size` no longer needs a gateway with 5 GiB of memory to spare. A 512 MiB upload through the gateway now grows the heap by about 3 MiB, where buffering it took about 1 GiB. Response bodies stream to the client the same way: a 512 MiB download grows the heap by about 3 MiB, where buffering it took about 1.3 GiB.

### Added

- `octopus serve --config` watches the files it loaded and, every 5 seconds, applies changed `routes` and `upstreams` without a restart. Upstreams the new config drops are removed. Other sections still need a restart, and a `--config` directory is expanded once at startup.
- `ServerBuilder::config_reload_interval` sets how often `config_paths` are polled.
- `Router::remove_routes_by_origin`.
- A push registration whose schemas can't be fetched yet is retried by the gateway itself, from 250ms backing off to 15s, for up to 10 minutes, as well as on each heartbeat. Clients that push once and never heartbeat, as forge does, get their routes as soon as the service answers.
- FARP route-table entries set their own route limits. `timeout` (a Go duration such as `30m0s`) becomes the route's timeout, `max_body_size` (bytes, 0 or absent = gateway default) its body limit, `rate_limit.requests_per_second` a per-route rate limit, and `cors` its CORS override. A neighbouring route without them keeps the gateway defaults. The other descriptor fields (`rate_limit` burst, strategy, key, status code and headers, `cors.exposed_headers`, `middleware`, `cache`, `metadata`, `public`, `deprecated`) are ignored.
- `Route::max_body_size` and `RouteBuilder::max_body_size` hold a per-route body limit.
- `gateway.stream_request_bodies` (default `true`). A body larger than `gateway.request_buffer_size`, or of unknown length (chunked, HTTP/2 without `Content-Length`), is forwarded as it arrives. Set it to `false` to buffer every body as before.
- `gateway.request_buffer_size` (default 1 MiB): the largest body of known length that is still buffered, and so can be retried.
- `routes[].buffer_request_body` (default `false`) buffers every body on a route, so its requests can be retried whatever their size.
- `gateway.stream_response_bodies` (default `true`). An upstream response body is forwarded to the client as it arrives unless a middleware in the chain needs it. Set it to `false` to buffer every response as before.
- `Middleware::needs_response_body`. Asked once the upstream's response head arrives; if no middleware returns `true`, the response runs back through the chain with an empty placeholder body and the upstream's body is attached after it. The default is `true`. Built-in middleware opts out unless it uses the body: compression for a response it will compress, caching for one it will store, deduplication for a request with an idempotency key, and body transforms with response rules for a JSON response.
- `HttpProxy::proxy_with_retry_unbuffered` and `HttpProxy::proxy_streaming_unbuffered` return the upstream response with its body unread.
- `octopus_http3::RequestBody`: an HTTP/3 request body as an `http_body::Body`, read from its QUIC stream as it is polled. `H3Handler::handle` is generic over the request body type.
- `HttpClient::send_h2_body` sends any body over the HTTP/2 pool, which now carries `UpstreamBody`; `StreamingBody::grpc` streams a gRPC request body with a per-message size limit (`GrpcMessageTooLarge`).
- `Middleware::needs_request_body`. A streamed request runs the middleware chain with an empty placeholder body; a middleware that returns `true` gets the body buffered instead. The default is `true`, so existing custom middleware still sees the body. Built-in middleware opts out unless it reads the body: the WAF with body inspection, body transforms with request rules, the retry middleware and the GraphQL layer on its endpoint keep it buffered.
- `gateway.max_connections_per_upstream` (default 128): the most HTTP/1.1 connections open to one upstream instance at a time, in use or pooled.

### Changed

- The Helm chart's `appVersion` and the bundled Kubernetes manifest pin `ghcr.io/xraph/octopus:0.6.0`.
- The `farp` crate is now 1.3.2, whose `RouteDescriptor` carries `max_body_size`.
- The minimum supported Rust version is now 1.89, which `kube` 4.2 requires. The image builds on `rust:1.89`.
- Kubernetes API types are now generated for Kubernetes 1.32 (`k8s-openapi` feature `v1_32`, previously `v1_30`); 0.28 supports 1.32 to 1.36.
- Regenerated CRDs: the `u16` port fields (`OctopusRoute` `convention.port` and `convention.routeRules[].portOverride`, `OctopusUpstream` `targets[].port`) now declare `maximum: 65535`, so the API server rejects values the operator could never parse. Descriptions keep their line breaks, and empty `categories` / `additionalPrinterColumns` are no longer emitted. Apply the CRDs from the chart again when upgrading.
- Timestamps the operator and admin API write (resource status conditions, `created_at` in the admin Kubernetes resource list) end in `Z` rather than `+00:00`. Both are RFC 3339.
- Retries apply only to buffered bodies. A request whose body was streamed (larger than `request_buffer_size`, or of unknown length) is sent once, with no retry. Requests with no body or a small one retry as before. Bodies between 1 MiB and `max_body_size` used to be retried and no longer are, unless you raise `request_buffer_size` or set `buffer_request_body` on the route.
- `max_body_size` is enforced on streamed bodies too. A `Content-Length` over the limit still gets `413` before anything is forwarded. A streamed body without one is counted as it passes, and when it crosses the limit the upstream request is aborted and the client gets `413`.
- A client that breaks off a streamed upload gets `400`, and the failure no longer counts against the upstream's circuit breaker.
- A route's own `max_body_size` (FARP route-table entries set it) replaces `max_body_size` for that route everywhere the gateway enforces it: the `Content-Length` check, buffered bodies and streamed ones. Other routes keep the gateway cap. It applies only while `gateway.request_limits` is enabled (the default).
- `routes[].timeout` now bounds the upstream attempt on the main proxy path. Before, only `gateway.request_timeout` applied there. For a streamed upload the timeout covers sending the whole body, so give upload routes a `timeout` longer than `request_timeout`.
- A request handed back unsent by a pooled upstream connection that had closed goes out on another connection instead of failing.
- The HTTP/1.1 upstream pool carries a boxed body (`octopus_proxy::UpstreamBody`) instead of `Full<Bytes>`, and `HttpClient::send_body` sends any such body with a per-call timeout. `HttpProxy::proxy_with_retry_timeout` and `HttpProxy::proxy_streaming` are new. `HttpClient::send` and `HttpProxy::proxy_with_retry` keep their signatures.
- Upstream response bodies stream to the client unless a middleware needs them. In the default chain that is compression: a successful, compressible (`text/*`, JSON, XML, JavaScript, or no `Content-Type`), not yet encoded response to a client that accepts a configured encoding is still buffered and compressed. Large binary downloads stream.
- On a streamed response, an upstream failure after the response head has been sent cuts the client's response off instead of answering `502`. Latency in metrics and the activity log is measured to the response head, and a retried attempt's response body is dropped unread instead of being read. The circuit breaker records an attempt when its response head arrives, for buffered and streamed responses alike.
- The upstream connection limit is enforced. It existed (128 per upstream instance) but was never applied, so the gateway opened as many connections as it had concurrent requests. A request that finds all of an instance's connections busy now waits for one, bounded by its timeout; raise `gateway.max_connections_per_upstream` if a single instance takes more concurrent requests than that.
- HTTP/3 request bodies are streamed like HTTP/1.1 and HTTP/2 ones instead of being read into memory whole before the request is handled. `max_body_size` (or a route's own limit) applies as the body arrives, a declared `Content-Length` is checked before anything is read, and a large or unknown-length body is streamed to the upstream. A 512 MiB HTTP/3 upload now grows the heap by about 6 MiB. A body that does not match its `Content-Length` fails the request, and a non-numeric `Content-Length` is answered `400`.
- gRPC request bodies stream to the upstream instead of being read whole first, so client-streaming and bidirectional RPCs work: each message goes out as it arrives. `max_body_size` (or a route's own) now bounds each gRPC message rather than the request's total, so long streams are not cut off; an oversize message gets `RESOURCE_EXHAUSTED` (`application/grpc-web-text` keeps a total limit). A client that breaks off its request stream before the upstream answers gets `CANCELLED`.

### Fixed

- FARP push registration with a manifest `version` newer than 1.1.x answered 500 `incompatible protocol version: manifest version 1.3.1, protocol version 1.1.0`, and forge retried it forever. Any `1.x.y` manifest is accepted now. Versions must be numeric `MAJOR.MINOR.PATCH`, with an optional pre-release or build suffix.
- A config hot reload cleared every route, FARP, admin API and Kubernetes routes included. It now replaces only the routes that came from config.
- Heartbeat and deregister decode a path-escaped instance id, so `DELETE /_farp/v1/deregister/payments%2F7f9c` finds `payments/7f9c`.
- A manifest the farp registry can't convert answers an error in place of panicking the request.
- With the `validation` feature, the manifest JSON schema rejected what farp's Go `ServiceNode` serves: schema types such as `openapi` listed as capabilities, and the empty checksum of a manifest with no schemas. Capabilities are now any non-empty string and the checksum may be empty. The health endpoint must now be non-empty, as the built-in check already required.
- HTTP/1.1 upstream connections are reused after a response body. A connection still reading its response body when the response head arrived was closed instead of returned to the pool, so most requests with a non-trivial response body opened a new connection. It is now pooled and handed out again once the body is done.
- The pool's active connection count no longer grows on every failed request; a connection dropped on an error path is no longer counted as in use.
- A request that arrived over HTTP/3 was forwarded to the upstream marked as HTTP/3, which hyper's HTTP/1.1 client rejects with a panic in the connection task, so every HTTP/3 request to an HTTP/1.1 upstream failed with `502`. Upstream requests now always go out as HTTP/1.1 (HTTP/1.0 is kept).
- The admin API and the SSE and gRPC proxies read request bodies without any limit. They bypassed the request limits entirely (URI length and header size as well as `max_body_size`), so a large or endless body on one of them was read into memory whole. They now apply the same checks as every other request. The admin API and SSE read the body only up to `max_body_size`, or the route's own limit, answering `413` beyond it, and an oversize SSE body no longer reaches the upstream. gRPC streams its body with a per-message limit (see Changed).

### Security

- `kube` 0.96 → 4.2.1 (RUSTSEC-2026-0600: the `openssl-tls` connector trusted OpenSSL's default CA store as well as the cluster CA; Octopus only enables `rustls-tls`, but 0.96 has no patched release). `k8s-openapi` moves to 0.28 and `schemars` to 1.x with it.
- `url` 2.5.9 (RUSTSEC-2026-0592) and `serde_json` 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650).

## [0.5.0] - 2026-10-23

You can now scope routes to hostnames, run admin and FARP on a private port, and authenticate both with tokens a machine can send. A config that sets none of the new keys still behaves as 0.4.1, apart from the items under Changed.

### Added

- `routes[].hosts` scopes a static route to exact hostnames or `*.zone` wildcards. Empty means any host. `*.acme.dev` never matches the apex `acme.dev`, and `/p/*` never matches `/p`.
- `routes[].id` gives a route a stable name. Ids are unique, and `route-<number>` is reserved for the positional ids the admin API shows for routes without one.
- Admin routes are addressed by id. `PUT /admin/api/routes/{id}` is an idempotent upsert that writes one entry per method and host, `GET` and `DELETE` answer 404 for a missing id, and `POST` generates an id when you leave it out. A conflict with another declared route on the same method, path and host answers 409 with the other route's id. `GET /admin/api/routes` reports `route_id`, `host` and `origin` for every entry.
- A route you declare, in config or through the admin API, shadows a FARP route on the same host and path whatever the priorities. Delete it and the FARP route comes back.
- `admin.listen` starts a second, plain-HTTP listener (9090 in the bundled manifests) for the admin UI, admin API, FARP and `/metrics`. With it set, the gateway port serves only proxied traffic and probes, which answer on both ports.
- `OCTOPUS_ADMIN_API_TOKEN`, accepted as a bearer token in the `Authorization` header or as the `X-Octopus-Admin-Token` header. Use `X-Octopus-Admin-Token` through the Kubernetes API service proxy, which strips `Authorization`.
- `admin.require_auth: true` refuses to start without admin credentials.
- A sign-in form on the admin 401 page when password login is enabled.
- `farp.registration_token`. With it set, every FARP request other than GET and HEAD needs the token as a bearer token or `X-Octopus-Farp-Token`.
- `farp.gateway.hostnames` binds FARP routes to every listed hostname and no other. The single `farp.gateway.hostname` still works.
- `GET` and `PUT /admin/api/farp/binding` read and change the FARP hostnames at runtime (in memory only).
- `farp.*` Service annotations on Kubernetes, so path keys such as `farp.openapi.path` can hold a `/`, and `farp.port` to pick one port by number or name.
- Push registration without a manifest builds one from `farp.openapi.path` in the instance metadata. When a schema fetch fails, the service keeps its current routes, the response says `schemas_applied: 0`, and Octopus retries on the next heartbeat.
- `PUT /admin/api/upstreams/{name}` accepts a body without `name`.
- Each GitHub release carries `octopus-image-digests.json` with the image index digest and the `linux/amd64` and `linux/arm64` digests.
- The Helm chart puts the admin port on its own ClusterIP Service (`<release>-octopus-admin`).

### Changed

- Empty `methods` on a route now means every method, as the docs always said.
- `octopus serve` now reads `OCTOPUS_ADMIN_PASSWORD` and the other `OCTOPUS_ADMIN_*` variables. Before, only the standalone admin binary did. The server-rendered admin pages need a session once auth is on.
- Push-registered FARP routes strip `/{service}` before proxying, the same as discovered ones.
- FARP deregistration removes the service's routes and upstream. Re-registration replaces them.
- A heartbeat for an instance the gateway doesn't know answers 404, so the caller re-registers.
- Operator-managed routes carry origin `kubernetes`. They don't shadow FARP routes: the two compete on host specificity, then priority.
- Lowercase `methods` (`get`) now route as GET.
- `upstreams[].lb_policy` and instance `weight` from config are honoured. A 0.4.1 config that set either will balance differently.
- Kubernetes Service annotations prefixed `farp.` merge into the instance metadata, so an annotation alone can opt a Service in when no `label_selector` is set.
- The bundled Kubernetes and Helm manifests set `admin.listen: "0.0.0.0:9090"` and pin `ghcr.io/xraph/octopus:0.5.0`.
- Release images are tagged `0.5.0`, `0.5` and `sha-<commit>` only. `latest` stays at 0.4.1 and won't move again.
- Outbound HTTP in `octopus-auth` (OIDC discovery and JWKS, introspection, forward auth, OPA, AuthZEN) and `octopus-farp` uses rustls with the platform verifier in place of native-tls. TLS 1.0 and 1.1 are refused. On a Linux host with no CA bundle those clients fail to build and the auth provider isn't registered; the official image ships `ca-certificates`.
- The minimum supported Rust version is now 1.88. Current dependency releases already needed it, and the image builds on `rust:1.88`.
- Library API: `apply_gateway_binding` is replaced by `expand_gateway_binding`, `GatewayBinding.host` became `hosts`, `RegistryBackend::Consul` holds an `octopus_farp::fetcher::ConsulKvClient`, and `IntrospectionProvider::with_client` takes a reqwest 0.13 `Client`.

### Fixed

- Layered configs keep routes with the same path on different hosts.
- The `Host` header is matched lowercased, without its port and without one trailing dot, and an IPv6 `[::1]:8080` host keeps its brackets.
- The `consul-backend` FARP registry works. The old blocking client never decoded values.
- `start_time` in `GET /admin/api/system/info` is captured once at startup and no longer drifts between calls.

### Security

- Cleared every open RustSec advisory without new audit ignores (h2, quinn-proto, rustls, rustls-webpki, webpki-roots). h2 0.3, hyper 0.14, reqwest 0.11 and tonic 0.11 are gone from the dependency tree.
- Moved zstd to 0.14.3, zstd-safe to 8.2.0 and zstd-sys to 2.1.2, past RUSTSEC-2026-0391, RUSTSEC-2026-0398, RUSTSEC-2026-0403 and RUSTSEC-2026-0410. octopus-compression and octopus-middleware now depend on zstd 0.14 directly, and async-compression 0.4.51 (compression-codecs 0.4.46) puts the tower-http compression path on the same fixed versions.
- Admin and FARP tokens are compared by SHA-256 digest, redacted from debug output and request logs, and never serialized.
