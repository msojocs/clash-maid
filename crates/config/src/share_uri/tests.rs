use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

use super::*;

fn yaml(text: &str) -> Mapping {
    serde_yaml_ng::from_str(text).unwrap()
}

fn keys(map: &Mapping) -> Vec<&str> {
    map.keys().filter_map(Value::as_str).collect()
}

#[track_caller]
fn check(link: &str, expected: &str) {
    let parsed = parse(link).unwrap_or_else(|e| panic!("{link}: {e}"));
    assert_eq!(parsed, yaml(expected), "{link}");
    assert_eq!(keys(&parsed)[..4], ["name", "type", "server", "port"], "{link}");
}

#[test]
fn shadowsocks() {
    // base64 的方法和密码，obfs 插件，名字是百分号编码的中文
    let user = URL_SAFE_NO_PAD.encode("aes-256-gcm:pa+ss:word");
    check(
        &format!(
            "ss://{user}@ss.example.net:8388/?plugin=obfs-local%3Bobfs%3Dtls%3Bobfs-host%3Dcdn.example.org#%E9%A6%99%E6%B8%AF%2001"
        ),
        "{name: 香港 01, type: ss, server: ss.example.net, port: 8388, cipher: aes-256-gcm, password: 'pa+ss:word', \
         udp: true, plugin: obfs, plugin-opts: {mode: tls, host: cdn.example.org}}",
    );
    // 明文的 2022 方法，IPv6 地址，没有名字
    check(
        "ss://2022-blake3-aes-128-gcm:a2V5LWtleS1rZXk%3D@[2001:db8::5]:443?uot=1",
        "{name: '[2001:db8::5]:443', type: ss, server: '2001:db8::5', port: 443, cipher: 2022-blake3-aes-128-gcm, \
         password: a2V5LWtleS1rZXk=, udp: true, udp-over-tcp: true}",
    );
    // 旧格式：整体 base64，带填充
    let whole = STANDARD.encode("chacha20-ietf-poly1305:secret@10.1.2.3:9000");
    check(
        &format!("ss://{whole}#old"),
        "{name: old, type: ss, server: 10.1.2.3, port: 9000, cipher: chacha20-ietf-poly1305, password: secret, udp: true}",
    );
    // v2ray-plugin 的开关参数
    let user = STANDARD.encode("aes-128-gcm:pw");
    check(
        &format!("ss://{user}@a.example:80?plugin=v2ray-plugin%3Btls%3Bhost%3Dw.example%3Bpath%3D%2Fws#v"),
        "{name: v, type: ss, server: a.example, port: 80, cipher: aes-128-gcm, password: pw, udp: true, \
         plugin: v2ray-plugin, plugin-opts: {mode: websocket, tls: true, host: w.example, path: /ws}}",
    );
}

#[test]
fn shadowsocks_r() {
    let password = URL_SAFE_NO_PAD.encode("hunter2");
    let params = format!(
        "obfsparam={}&protoparam={}&remarks={}&group={}",
        URL_SAFE_NO_PAD.encode("download.example"),
        URL_SAFE_NO_PAD.encode("32:abc"),
        URL_SAFE_NO_PAD.encode("日本 A"),
        URL_SAFE_NO_PAD.encode("g"),
    );
    let body = format!("ssr.example:2333:auth_aes128_md5:aes-256-cfb:tls1.2_ticket_auth:{password}/?{params}");
    check(
        &format!("ssr://{}", URL_SAFE_NO_PAD.encode(body)),
        "{name: 日本 A, type: ssr, server: ssr.example, port: 2333, cipher: aes-256-cfb, password: hunter2, \
         protocol: auth_aes128_md5, obfs: tls1.2_ticket_auth, protocol-param: '32:abc', obfs-param: download.example, udp: true}",
    );
    // 没有参数，地址是 IPv6
    let body = format!("2001:db8::9:80:origin:none:plain:{password}");
    check(
        &format!("ssr://{}", STANDARD.encode(body)),
        "{name: '[2001:db8::9]:80', type: ssr, server: '2001:db8::9', port: 80, cipher: none, password: hunter2, \
         protocol: origin, obfs: plain, udp: true}",
    );
}

#[test]
fn vmess() {
    // 端口是字符串、aid 是数字，ws + tls，sni 缺省时用伪装域名
    let json = r#"{"v":"2","ps":"node","add":"v.example","port":"443","id":"11111111-2222-3333-4444-555555555555",
        "aid":0,"scy":"","net":"ws","type":"none","host":"front.example","path":"/ray","tls":"tls","fp":"chrome","alpn":"h2,http/1.1"}"#;
    check(
        &format!("vmess://{}", STANDARD.encode(json)),
        "{name: node, type: vmess, server: v.example, port: 443, uuid: 11111111-2222-3333-4444-555555555555, alterId: 0, \
         cipher: auto, udp: true, tls: true, servername: front.example, alpn: [h2, http/1.1], client-fingerprint: chrome, \
         network: ws, ws-opts: {path: /ray, headers: {Host: front.example}}}",
    );
    // grpc 的服务名在 path 中；tcp + http 伪装
    let json =
        r#"{"ps":"g","add":"1.2.3.4","port":8443,"id":"u","aid":"2","scy":"aes-128-gcm","net":"grpc","path":"svc"}"#;
    check(
        &format!("vmess://{}", URL_SAFE_NO_PAD.encode(json)),
        "{name: g, type: vmess, server: 1.2.3.4, port: 8443, uuid: u, alterId: 2, cipher: aes-128-gcm, udp: true, \
         network: grpc, grpc-opts: {grpc-service-name: svc}}",
    );
    let json = r#"{"add":"h.example","port":80,"id":"u","net":"tcp","type":"http","host":"x.example","path":"/a"}"#;
    check(
        &format!("vmess://{}", STANDARD.encode(json)),
        "{name: 'h.example:80', type: vmess, server: h.example, port: 80, uuid: u, alterId: 0, cipher: auto, udp: true, \
         network: http, http-opts: {path: [/a], headers: {Host: [x.example]}}}",
    );
    // URL 写法
    check(
        "vmess://u@v.example:443?security=tls&type=grpc&serviceName=s&sni=v.example#url",
        "{name: url, type: vmess, server: v.example, port: 443, uuid: u, alterId: 0, cipher: auto, udp: true, \
         tls: true, servername: v.example, network: grpc, grpc-opts: {grpc-service-name: s}}",
    );
}

#[test]
fn vless_and_trojan() {
    check(
        "vless://9b3e@r.example:443?encryption=none&flow=xtls-rprx-vision&security=reality&sni=www.example.com\
         &fp=firefox&pbk=Pub-Key_123&sid=6ba8&type=tcp&headerType=none#reality",
        "{name: reality, type: vless, server: r.example, port: 443, uuid: 9b3e, flow: xtls-rprx-vision, udp: true, \
         tls: true, servername: www.example.com, client-fingerprint: firefox, \
         reality-opts: {public-key: Pub-Key_123, short-id: 6ba8}}",
    );
    check(
        "vless://9b3e@w.example:8080?type=ws&host=cdn.example&path=%2Fv%3Fed%3D2048&allowInsecure=1&security=tls",
        "{name: 'w.example:8080', type: vless, server: w.example, port: 8080, uuid: 9b3e, udp: true, tls: true, \
         skip-cert-verify: true, network: ws, ws-opts: {path: /v?ed=2048, headers: {Host: cdn.example}}}",
    );
    check(
        "vless://9b3e@h.example:443?security=tls&type=http&host=a.example,b.example&path=%2Fh2",
        "{name: 'h.example:443', type: vless, server: h.example, port: 443, uuid: 9b3e, udp: true, tls: true, \
         network: h2, h2-opts: {host: [a.example, b.example], path: /h2}}",
    );
    check(
        "trojan://p%40ss@t.example:443?sni=s.example&type=grpc&serviceName=tg&alpn=h2#T",
        "{name: T, type: trojan, server: t.example, port: 443, password: p@ss, udp: true, sni: s.example, alpn: [h2], \
         network: grpc, grpc-opts: {grpc-service-name: tg}}",
    );
}

#[test]
fn hysteria_family() {
    check(
        "hysteria://hy.example:36712?protocol=udp&auth=tok&peer=sni.example&insecure=1&upmbps=50&downmbps=200\
         &alpn=hysteria&obfs=xplus&obfsParam=mask#hy1",
        "{name: hy1, type: hysteria, server: hy.example, port: 36712, auth-str: tok, protocol: udp, up: 50, down: 200, \
         obfs: mask, sni: sni.example, alpn: [hysteria], skip-cert-verify: true}",
    );
    check(
        "hysteria2://letmein@hy2.example:443,20000-30000/?sni=a.example&obfs=salamander&obfs-password=salt&insecure=0#hy2",
        "{name: hy2, type: hysteria2, server: hy2.example, port: 443, ports: '443,20000-30000', password: letmein, \
         obfs: salamander, obfs-password: salt, sni: a.example}",
    );
    // hy2 简写，省略端口时为 443
    check(
        "hy2://pw@hy2.example?pinSHA256=AB%3ACD",
        "{name: 'hy2.example:443', type: hysteria2, server: hy2.example, port: 443, password: pw, fingerprint: 'AB:CD'}",
    );
}

#[test]
fn tuic_wireguard_anytls() {
    check(
        "tuic://uuid-1:pw@tu.example:443?congestion_control=bbr&udp_relay_mode=quic&alpn=h3&sni=tu.example\
         &allow_insecure=1&disable_sni=0#tuic",
        "{name: tuic, type: tuic, server: tu.example, port: 443, uuid: uuid-1, password: pw, \
         congestion-controller: bbr, udp-relay-mode: quic, alpn: [h3], sni: tu.example, skip-cert-verify: true, udp: true}",
    );
    check(
        "tuic://only-token@tu.example:10443",
        "{name: 'tu.example:10443', type: tuic, server: tu.example, port: 10443, token: only-token, udp: true}",
    );
    check(
        "wireguard://cHJpdmF0ZQ%3D%3D@wg.example:51820?publickey=cHVibGlj%2B%3D&address=10.7.0.2%2F32%2Cfd00%3A%3A2%2F128\
         &reserved=1,2,3&mtu=1280#wg",
        "{name: wg, type: wireguard, server: wg.example, port: 51820, private-key: cHJpdmF0ZQ==, public-key: cHVibGlj+=, \
         ip: 10.7.0.2, ipv6: 'fd00::2', reserved: [1, 2, 3], mtu: 1280, udp: true}",
    );
    check(
        "anytls://secret@any.example:8443?sni=any.example&insecure=1#a",
        "{name: a, type: anytls, server: any.example, port: 8443, password: secret, sni: any.example, \
         skip-cert-verify: true, udp: true}",
    );
}

#[test]
fn socks_and_http() {
    check(
        "socks5://user:p%3Aw@127.0.0.1:1080#local",
        "{name: local, type: socks5, server: 127.0.0.1, port: 1080, username: user, password: 'p:w', udp: true}",
    );
    check(
        &format!("socks://{}@s.example:1080", STANDARD.encode("bob:pw")),
        "{name: 's.example:1080', type: socks5, server: s.example, port: 1080, username: bob, password: pw, udp: true}",
    );
    check("http://h.example:3128", "{name: 'h.example:3128', type: http, server: h.example, port: 3128}");
    check(
        "https://u:p@h.example:443?sni=x.example#tls",
        "{name: tls, type: http, server: h.example, port: 443, username: u, password: p, tls: true, sni: x.example}",
    );
}

#[test]
fn errors() {
    assert_eq!(parse("naive+https://a.example:443"), Err(ShareUriError::Scheme("naive+https".into())));
    assert_eq!(parse("just text"), Err(ShareUriError::NotLink));
    assert_eq!(parse("trojan://pw@t.example"), Err(ShareUriError::Missing("port")));
    assert_eq!(parse("trojan://pw@t.example:99999"), Err(ShareUriError::Port("99999".into())));
    assert_eq!(parse("trojan://t.example:443"), Err(ShareUriError::Missing("password")));
    assert_eq!(parse("vless://u@:443"), Err(ShareUriError::Missing("server")));
    assert_eq!(parse("vmess://not-base64!"), Err(ShareUriError::Invalid("vmess link")));
    assert_eq!(parse("ss://%%%"), Err(ShareUriError::Invalid("base64")));
    assert_eq!(parse("wg://k@w.example:1"), Err(ShareUriError::Missing("public key")));
    let ssr = URL_SAFE_NO_PAD.encode("host:80:origin:none");
    assert_eq!(parse(&format!("ssr://{ssr}")), Err(ShareUriError::Invalid("ssr link")));
    let ssr = URL_SAFE_NO_PAD.encode("host:80::none:plain:cHc");
    assert_eq!(parse(&format!("ssr://{ssr}")), Err(ShareUriError::Missing("protocol")));
}

#[test]
fn many_lines() {
    let results = parse_lines("\n  trojan://a@x.example:1#one \r\n\nbad\nhttp://y.example:2\n");
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].as_ref().unwrap().get("name"), Some(&Value::from("one")));
    assert_eq!(results[1], Err(ShareUriError::NotLink));
    assert!(results[2].is_ok());
    assert!(is_link(" HY2://x@y"));
    assert!(!is_link("proxies:\n  - {name: a}"));
    assert!(!is_link("ftp://x"));
}
