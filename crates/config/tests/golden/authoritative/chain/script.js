function main(config) {
  config.mode = "direct";
  config["log-level"] = "debug";
  config["external-controller-unix"] = "/tmp/other.sock";
  delete config["mixed-port"];
  config["routing-mark"] = 6666;
  return config;
}
