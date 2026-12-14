import { createHash } from "node:crypto";
import type { FastifyReply, FastifyRequest } from "fastify";
import { chooseEncoding, compressSync, withVaryEncoding, type Encoding } from "./encoding.js";

// LumaArcade's own pages (welcome, how it works, docs, updates): each final
// page gets an ETag once, and a browser that already has it gets a 304.

export interface Page {
  html: string;
  etag: string;
  /** Compressed copies, made the first time a browser asks for one. */
  encoded?: Partial<Record<Encoding, Buffer>>;
}

/** Small pages aren't worth compressing. */
const MIN_COMPRESS = 1024;

/** The ETag of this page in one encoding: each encoded body is different bytes. */
function etagFor(page: Page, encoding: Encoding | null): string {
  if (!encoding) return page.etag;
  return `${page.etag.slice(0, -1)}-${encoding === "br" ? "br" : "gz"}"`;
}

/** The page's compressed body, made once and kept with the page. */
function encodedBody(page: Page, encoding: Encoding): Buffer {
  const cache = (page.encoded ??= {});
  return (cache[encoding] ??= compressSync(encoding, page.html));
}

const built = new Map<string, Page>();

/** A page with its ETag (sha1 of the final text, quoted). */
export function pageOf(html: string): Page {
  return { html, etag: `"${createHash("sha1").update(html).digest("hex")}"` };
}

/** The page for this key, built (and hashed) only the first time. The key
 * names everything the page depends on (its file, privacy, the site address). */
export function memoPage(key: string, build: () => string): Page {
  let page = built.get(key);
  if (!page) {
    // The address in the key comes from the visitor's Host header: keep this small.
    if (built.size >= 64) built.clear();
    page = pageOf(build());
    built.set(key, page);
  }
  return page;
}

/** Tests: forget the built pages. */
export function resetPages(): void {
  built.clear();
}

function matches(header: string | undefined, etag: string): boolean {
  if (!header) return false;
  return header.split(",").some((t) => {
    const tag = t.trim();
    return tag === "*" || tag === etag || tag === `W/${etag}`;
  });
}

/** Sends the page (brotli or gzip when the browser takes it), or 304 when the
 * browser already has this version in the encoding it would get. */
export function sendPage(request: FastifyRequest, reply: FastifyReply, page: Page, cacheControl: string): FastifyReply {
  const encoding = page.html.length >= MIN_COMPRESS ? chooseEncoding(request.headers["accept-encoding"]) : null;
  const etag = etagFor(page, encoding);
  reply.header("cache-control", cacheControl).header("etag", etag).header("vary", withVaryEncoding(reply.getHeader("vary")));
  if (matches(request.headers["if-none-match"], etag)) return reply.code(304).send();
  reply.type("text/html; charset=utf-8");
  if (!encoding) return reply.send(page.html);
  return reply.header("content-encoding", encoding).send(encodedBody(page, encoding));
}
