import { brotliCompress, brotliCompressSync, constants, gzip, gzipSync } from "node:zlib";
import { promisify } from "node:util";

// Compression shared by the pages (htmlEtag.ts: compressed once per page) and
// big JSON answers (server.ts). Brotli at quality 5 is the usual dynamic
// setting: close to the best ratio at a fraction of the cost.

export type Encoding = "br" | "gzip";

const brotliAsync = promisify(brotliCompress);
const gzipAsync = promisify(gzip);

const BROTLI = (size: number) => ({
  params: { [constants.BROTLI_PARAM_QUALITY]: 5, [constants.BROTLI_PARAM_SIZE_HINT]: size },
});

/** The best encoding an Accept-Encoding header allows (br, then gzip), or null for none. */
export function chooseEncoding(header: string | string[] | undefined): Encoding | null {
  if (!header) return null;
  const q = new Map<string, number>();
  for (const part of (Array.isArray(header) ? header.join(",") : header).split(",")) {
    const [name, ...params] = part.trim().toLowerCase().split(";");
    if (!name) continue;
    let value = 1;
    for (const p of params) {
      const m = /^\s*q\s*=\s*([0-9.]+)\s*$/.exec(p);
      if (m) value = Number(m[1]);
    }
    q.set(name.trim(), Number.isFinite(value) ? value : 0);
  }
  const ok = (name: string) => (q.get(name) ?? q.get("*") ?? 0) > 0;
  if (ok("br")) return "br";
  if (ok("gzip") || ok("x-gzip")) return "gzip";
  return null;
}

export function compressSync(encoding: Encoding, data: Buffer | string): Buffer {
  const buf = typeof data === "string" ? Buffer.from(data) : data;
  return encoding === "br" ? brotliCompressSync(buf, BROTLI(buf.length)) : gzipSync(buf, { level: 6 });
}

export function compressAsync(encoding: Encoding, data: Buffer | string): Promise<Buffer> {
  const buf = typeof data === "string" ? Buffer.from(data) : data;
  return encoding === "br" ? brotliAsync(buf, BROTLI(buf.length)) : gzipAsync(buf, { level: 6 });
}

/** Adds Accept-Encoding to a Vary header value. */
export function withVaryEncoding(vary: unknown): string {
  const current = Array.isArray(vary) ? vary.join(", ") : typeof vary === "string" ? vary : "";
  if (current.trim() === "*" || /(^|,)\s*accept-encoding\s*(,|$)/i.test(current)) return current || "Accept-Encoding";
  return current ? `${current}, Accept-Encoding` : "Accept-Encoding";
}
