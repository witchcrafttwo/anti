import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import solc from "solc";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, "..");
const srcPath = path.join(rootDir, "src", "MorphoFlashLiquidator.sol");
const outDir = path.join(rootDir, "artifacts");

const source = fs.readFileSync(srcPath, "utf8");
const input = {
  language: "Solidity",
  sources: {
    "MorphoFlashLiquidator.sol": { content: source },
  },
  settings: {
    optimizer: { enabled: true, runs: 1000 },
    viaIR: true,
    evmVersion: "paris",
    outputSelection: {
      "*": {
        "*": ["abi", "evm.bytecode.object", "evm.deployedBytecode.object"],
      },
    },
  },
};

const output = JSON.parse(solc.compile(JSON.stringify(input)));

let hasError = false;
if (output.errors) {
  for (const err of output.errors) {
    const line = `[${err.severity.toUpperCase()}] ${err.formattedMessage}`;
    if (err.severity === "error") {
      hasError = true;
      console.error(line);
    } else {
      console.warn(line);
    }
  }
}
if (hasError) {
  process.exit(1);
}

const contract = output.contracts["MorphoFlashLiquidator.sol"]["MorphoFlashLiquidator"];
if (!contract || !contract.evm?.bytecode?.object) {
  console.error("Compilation produced no bytecode for MorphoFlashLiquidator");
  process.exit(1);
}

fs.mkdirSync(outDir, { recursive: true });
const artifact = {
  contractName: "MorphoFlashLiquidator",
  compiler: solc.version(),
  evmVersion: "paris",
  abi: contract.abi,
  bytecode: "0x" + contract.evm.bytecode.object,
  deployedBytecodeBytes: contract.evm.deployedBytecode.object.length / 2,
};

const outPath = path.join(outDir, "MorphoFlashLiquidator.json");
fs.writeFileSync(outPath, JSON.stringify(artifact, null, 2) + "\n", "utf8");
console.log(
  `Compiled MorphoFlashLiquidator successfully -> ${outPath} (runtime size: ${artifact.deployedBytecodeBytes} bytes)`
);
