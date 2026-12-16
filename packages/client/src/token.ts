export function validateBearerToken(token: unknown): string {
  if (typeof token !== "string" ||
      token.length === 0 ||
      /[\s\x00-\x1F\x7F]/u.test(token) ||
      !/^[A-Za-z0-9\-._~+/]+=*$/.test(token)) {
    throw new TypeError("Invalid bearer token");
  }
  return token;
}
