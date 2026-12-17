# Test guests of fastedge-run

Two small apps with the same routes, one per app interface:

| Crate | Interface | Built file |
|---|---|---|
| `http-handler-app` | `gcore:fastedge/http-handler` | `http_handler_app.wasm` |
| `wasi-http-app` | `wasi:http/incoming-handler` (`--wasi-http`) | `wasi_http_app.wasm` |

`src/guest_tests.rs` runs requests through them. The built components are committed in
`src/fixtures/`, so the tests need no wasm toolchain. After changing a guest, rebuild and copy:

```bash
rustup target add wasm32-wasip2
cd fixtures
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/{http_handler_app,wasi_http_app}.wasm ../src/fixtures/
```

This directory is its own cargo workspace and is not built with fastedge-lib.
