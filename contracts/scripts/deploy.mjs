import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import dotenv from "dotenv";
import { ethers } from "ethers";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, "..");

dotenv.config({ path: path.join(rootDir, ".env.deploy") });

const KYBER_ROUTER = "0x6131B5fae19EA4f9D964eAc0408E4408b66337b5";
const LIFI_DIAMOND = "0x1231DEB6f5749EF6cE6943a275A1D3E7486F4EaE";

const CHAIN_PRESETS = {
  katana: {
    chainId: 747474,
    rpc: "https://rpc.katana.network",
    morpho: "0xD50F2DffFd62f94Ee4AEd9ca05C61d0753268aBc",
    wrappedNative: "0x0000000000000000000000000000000000000000", // vbETH is bridge token; set WETH9 if applicable
    defaultGasTopUpEth: "0.02",
    routers: [
      "0xac4c6e212a361c968f1725b4d055b47e63f80b75", // SushiSwap v7 RouteProcessor
      LIFI_DIAMOND,
    ],
  },
  worldchain: {
    chainId: 480,
    rpc: "https://worldchain-mainnet.g.alchemy.com/public",
    morpho: "0xE741BC7c34758b4caE05062794E8Ae24978AF432",
    wrappedNative: "0x4200000000000000000000000000000000000006", // WETH
    defaultGasTopUpEth: "0.02",
    routers: [
      LIFI_DIAMOND,
      "0x091AD9e2e6e5eD44c1c66dB50e49A601F9f36cF6", // Uniswap V3 SwapRouter02
    ],
  },
  hyperevm: {
    chainId: 999,
    rpc: "https://rpc.hyperliquid.xyz/evm",
    morpho: "0x68e37dE8d93d3496ae143F2E900490f6280C57cD",
    wrappedNative: "0x5555555555555555555555555555555555555555", // WHYPE
    defaultGasTopUpEth: "2.0", // 2 HYPE
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
  monad: {
    chainId: 143,
    rpc: "https://rpc.monad.xyz",
    morpho: "0xD5D960E8C380B724a48AC59E2DfF1b2CB4a1eAee",
    wrappedNative: "0x3bd359C1119dA7Da1D913D1C4D2B7c461115433A", // WMON
    defaultGasTopUpEth: "5.0", // 5 MON
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
  ethereum: {
    chainId: 1,
    rpc: "https://ethereum-rpc.publicnode.com",
    morpho: "0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb",
    wrappedNative: "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", // WETH
    defaultGasTopUpEth: "0.05",
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
  base: {
    chainId: 8453,
    rpc: "https://base-rpc.publicnode.com",
    morpho: "0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb",
    wrappedNative: "0x4200000000000000000000000000000000000006", // WETH
    defaultGasTopUpEth: "0.02",
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
  arbitrum: {
    chainId: 42161,
    rpc: "https://arb1.arbitrum.io/rpc",
    morpho: "0x6c247b1F6182318877311737BaC0844bAa518F5e",
    wrappedNative: "0x82aF49447D8a07e3bd95BD0d56f35241523fBab1", // WETH
    defaultGasTopUpEth: "0.02",
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
  optimism: {
    chainId: 10,
    rpc: "https://optimism-rpc.publicnode.com",
    morpho: "0xce95AfbB8EA029495c66020883F87aaE8864AF92",
    wrappedNative: "0x4200000000000000000000000000000000000006", // WETH
    defaultGasTopUpEth: "0.02",
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
  polygon: {
    chainId: 137,
    rpc: "https://polygon-bor-rpc.publicnode.com",
    morpho: "0x1bF0c2541F820E775182832f06c0B7Fc27A25f67",
    wrappedNative: "0x0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270", // WPOL
    defaultGasTopUpEth: "20.0", // 20 POL
    routers: [KYBER_ROUTER, LIFI_DIAMOND],
  },
};

const chainArg = (process.argv[2] || process.env.DEPLOY_CHAIN || "").trim().toLowerCase();
const preset = CHAIN_PRESETS[chainArg];
if (!preset) {
  console.error(
    `Usage: npm run deploy -- <chain>\nSupported chains: ${Object.keys(CHAIN_PRESETS).join(", ")}`
  );
  process.exit(1);
}

const artifactPath = path.join(rootDir, "artifacts", "MorphoFlashLiquidator.json");
if (!fs.existsSync(artifactPath)) {
  console.error("Artifact not found. Run `npm run compile` first.");
  process.exit(1);
}
const artifact = JSON.parse(fs.readFileSync(artifactPath, "utf8"));

const privateKey = (process.env.DEPLOYER_PRIVATE_KEY || "").trim();
if (!privateKey || privateKey.includes("YOUR_")) {
  console.error("DEPLOYER_PRIVATE_KEY is missing in contracts/.env.deploy");
  process.exit(1);
}

const rpcUrl = (process.env.DEPLOY_RPC_URL || preset.rpc).trim();
const provider = new ethers.JsonRpcProvider(rpcUrl);
const wallet = new ethers.Wallet(privateKey, provider);

const net = await provider.getNetwork();
if (Number(net.chainId) !== preset.chainId) {
  console.error(`Chain ID mismatch: RPC returned ${net.chainId}, expected ${preset.chainId} (${chainArg})`);
  process.exit(1);
}

const executorAddr = (process.env.EXECUTOR_ADDRESS || wallet.address).trim();
const profitRecipient = (process.env.PROFIT_RECIPIENT || wallet.address).trim();
const wrappedNative = (process.env.WRAPPED_NATIVE_ADDRESS || preset.wrappedNative).trim();
const gasTopUpTarget = ethers.parseEther(
  (process.env.GAS_TOP_UP_TARGET_NATIVE || preset.defaultGasTopUpEth).trim()
);
const gasReserveBps = Number((process.env.GAS_RESERVE_BPS || "3000").trim());

const extraRouters = (process.env.EXTRA_ALLOWED_ROUTERS || "")
  .split(",")
  .map((s) => s.trim())
  .filter(Boolean);
const routers = [...new Set([...preset.routers, ...extraRouters])];

const balance = await provider.getBalance(wallet.address);
console.log(`=== Deploying MorphoFlashLiquidator to ${chainArg} (chainId=${preset.chainId}) ===`);
console.log(`Deployer / Owner : ${wallet.address} (balance: ${ethers.formatEther(balance)} native)`);
console.log(`Executor         : ${executorAddr}`);
console.log(`Profit Recipient : ${profitRecipient}`);
console.log(`Morpho Core      : ${preset.morpho}`);
console.log(`Wrapped Native   : ${wrappedNative}`);
console.log(`Gas TopUp Target : ${ethers.formatEther(gasTopUpTarget)} native`);
console.log(`Gas Reserve Bps  : ${gasReserveBps} (${(gasReserveBps / 100).toFixed(1)}%)`);
console.log(`Allowed Routers  : ${routers.join(", ")}`);

if (balance === 0n) {
  console.error("Deployer wallet has 0 native gas balance. Fund it with a small amount of gas first.");
  process.exit(1);
}

const factory = new ethers.ContractFactory(artifact.abi, artifact.bytecode, wallet);
const contract = await factory.deploy(
  preset.morpho,
  executorAddr,
  profitRecipient,
  wrappedNative,
  gasTopUpTarget,
  gasReserveBps,
  routers
);

console.log(`Deployment TX sent: ${contract.deploymentTransaction().hash}`);
await contract.waitForDeployment();
const deployedAddr = await contract.getAddress();

console.log(`\n[SUCCESS] MorphoFlashLiquidator deployed at: ${deployedAddr}`);
console.log(`\nAdd these lines to .env.morpho.${chainArg}:`);
console.log(`LIQUIDATOR_CONTRACT_ADDRESS=${deployedAddr}`);
console.log(`EXECUTION_MODE=simulate_contract`);
