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
