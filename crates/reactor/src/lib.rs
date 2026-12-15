#![allow(missing_docs)]

wasmtime::component::bindgen!({
    path: "wit",
    world: "reactor-async",
    imports: {
        default: async,
        "gcore:db/sql": async | trappable,
        "gcore:db/kv": async | trappable,
    },
    with: { "wasi:io": wasmtime_wasi_io::bindings::wasi::io },
});
