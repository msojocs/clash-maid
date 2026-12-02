// 本项目自带的默认 PAC。%mixed-port% 在每次请求时替换为实际使用的端口。
function FindProxyForURL(url, host) {
  return "PROXY 127.0.0.1:%mixed-port%; SOCKS5 127.0.0.1:%mixed-port%; DIRECT";
}
