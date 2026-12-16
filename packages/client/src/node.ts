import { readFile } from "node:fs/promises";
import { WasmAgentHQError } from "./errors.js";
import type { TokenProvider } from "./types.js";
import { validateBearerToken } from "./token.js";

export function createServiceAccountTokenProvider(tokenFilePath: string): TokenProvider {
  if (typeof tokenFilePath !== "string" || tokenFilePath.length === 0) {
    throw new TypeError("A service-account token file path is required");
  }
  return async () => {
    let contents: string;
    try {
      contents = await readFile(tokenFilePath, "utf8");
    } catch {
      throw new WasmAgentHQError("Service-account token file could not be read");
    }
    const token = contents.replace(/(?:\r\n|\r|\n)+$/, "");
    try {
      return validateBearerToken(token);
    } catch {
      throw new WasmAgentHQError("Service-account bearer token is invalid");
    }
  };
}
