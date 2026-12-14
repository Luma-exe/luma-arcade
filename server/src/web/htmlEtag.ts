import { createHash } from "node:crypto";
import type { FastifyReply, FastifyRequest } from "fastify";

// LumaArcade's own pages (welcome, how it works, docs, updates): each final
// page gets an ETag once, and a browser that already has it gets a 304.

export interface Page {
  html: string;
  etag: string;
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

/** Sends the page, or 304 when the browser already has this version. */
export function sendPage(request: FastifyRequest, reply: FastifyReply, page: Page, cacheControl: string): FastifyReply {
  reply.header("cache-control", cacheControl).header("etag", page.etag);
  if (matches(request.headers["if-none-match"], page.etag)) return reply.code(304).send();
  return reply.type("text/html; charset=utf-8").send(page.html);
}
