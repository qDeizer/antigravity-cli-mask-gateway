use agy_gateway::{gz, wire};
use serde_json::Value;
use std::io::Read;

fn main() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/agy_flows.json.gz");
    let f = std::fs::File::open(path).unwrap();
    let mut s = String::new();
    flate2::read::GzDecoder::new(f).read_to_string(&mut s).unwrap();
    let v: Value = serde_json::from_str(&s).unwrap();
    let fl = v["flows"].as_array().unwrap();
    let (mut ok, mut bad) = (0, 0);
    for (i, flow) in fl.iter().enumerate() {
        let raw = flow["body"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(raw).unwrap();
        let re = wire::encode_body(&parsed);
        let g = gz::gzip_go(&re);
        let exp = flow["gzip_len"].as_u64().unwrap() as usize;
        if g.len() == exp { ok += 1; } else { bad += 1; println!("flow {i}: got {} exp {}", g.len(), exp); }
    }
    println!("gzip_len exact: {ok}/{} (bad {bad})", fl.len());
}
