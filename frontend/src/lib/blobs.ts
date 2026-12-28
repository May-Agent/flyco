/**
 * `Blob`/`File` byte reads that also work under jsdom (whose `Blob`
 * lacks `arrayBuffer`), plus the SHA-256 hex both handoff sides need.
 */

/** The blob's bytes — `FileReader`, since jsdom's Blob has no arrayBuffer. */
export function readBlob(blob: Blob): Promise<ArrayBuffer> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result as ArrayBuffer);
    reader.onerror = () =>
      reject(reader.error ?? new Error("the blob could not be read"));
    reader.readAsArrayBuffer(blob);
  });
}

export async function sha256Hex(bytes: Uint8Array): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", bytes as BufferSource);
  return Array.from(new Uint8Array(digest), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
}

/** Standard base64 — chunk-safe for multi-MiB files. */
export function base64Encode(bytes: Uint8Array): string {
  let raw = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    raw += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
  }
  return btoa(raw);
}

/** Strict canonical base64 → bytes; `null` on anything else. */
export function base64Decode(text: string): Uint8Array | null {
  try {
    const raw = atob(text);
    const bytes = new Uint8Array(raw.length);
    for (let i = 0; i < raw.length; i += 1) {
      bytes[i] = raw.charCodeAt(i);
    }
    // Canonical alphabet + padding parity: only an exact re-encode
    // proves the input was the canonical form.
    return base64Encode(bytes) === text ? bytes : null;
  } catch {
    return null;
  }
}

/** The per-file upload ceiling a daemon history row carries (1 MiB). */
export const MAY_UPLOAD_BYTES_MAX = 1024 * 1024;

/** The portable handoff transcript's total ceiling (1 GiB). */
export const MAY_TRANSCRIPT_BYTES_MAX = 1024 * 1024 * 1024;
