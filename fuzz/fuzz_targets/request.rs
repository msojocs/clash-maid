//! 服务收到的消息：任意字节都不能让解码崩溃或耗尽内存；解码出的请求编码后再解码不变

#![no_main]

use cg_service_ipc::{Request, bundle, decode, encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|frame: &[u8]| {
    let Ok(request) = decode::<Request>(frame) else {
        return;
    };
    if let Request::StartCore { bundle, .. } | Request::StageRuntime { bundle } = &request {
        let _ = bundle::validate(bundle);
    }
    let again = encode(&request).expect("a decoded request can be encoded");
    assert_eq!(decode::<Request>(&again).expect("an encoded request can be decoded"), request);
});
