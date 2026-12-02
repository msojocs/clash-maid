// 所有订阅共用：在最前面加一条拦截规则
function main(config, profileName) {
  console.log("global script for", profileName);
  config.rules = ["DOMAIN-SUFFIX,ads.example,REJECT", ...(config.rules || [])];
  return config;
}
