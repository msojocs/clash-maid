async function main(config, profileName) {
  const names = config.proxies.map((p) => p.name);
  config["proxy-groups"].push({
    name: "Auto",
    type: "url-test",
    proxies: names,
    url: "https://cp.example.com/generate_204",
    interval: 600,
    lazy: undefined,
  });
  config["proxy-groups"][0].proxies.unshift("Auto");
  console.info({ added: "Auto", members: names.length });
  console.warn("profile:", profileName);
  config["custom-flag"] = true;
  delete config.unused;
  return config;
}
