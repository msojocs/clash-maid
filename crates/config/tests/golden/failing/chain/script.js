function main(config) {
  console.log("before throwing");
  config.mode = "global";
  throw new Error("boom");
}
