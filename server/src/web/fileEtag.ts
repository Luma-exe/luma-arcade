import { stat } from "node:fs/promises";

// Validators for files served straight from disk (page pictures, landing
// media, game covers): a weak ETag from size and modified time, so a browser
// that already has the file gets a 304 instead of the bytes.

export interface FileInfo {
  size: number;
  etag: string;
}

/** The file's size and ETag, or null when it isn't a readable file. Async, so
 * a slow disk never stalls the server. */
export async function fileInfo(full: string): Promise<FileInfo | null> {
  try {
    const st = await stat(full);
    if (!st.isFile()) return null;
    return { size: st.size, etag: `W/"${st.size.toString(16)}-${Math.floor(st.mtimeMs).toString(16)}"` };
  } catch {
    return null;
  }
}

/** Does an If-None-Match header name this ETag (or "*")? Weak or strong compare. */
export function etagMatches(header: string | undefined, etag: string): boolean {
  if (!header) return false;
  const bare = etag.replace(/^W\//, "");
  return header.split(",").some((t) => {
    const tag = t.trim();
    return tag === "*" || tag.replace(/^W\//, "") === bare;
  });
}
