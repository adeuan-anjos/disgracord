import { randomBase64Url } from "./crypto.ts";
import type { Env, MediaUpload } from "./room_do.ts";

const MAX_MEDIA_BYTES = 8 * 1024 * 1024;
const MAX_DIMENSION = 8192;
const MEDIA_ID_PATTERN = /^[A-Za-z0-9_-]{16,32}$/;

interface Dimensions {
  width: number;
  height: number;
}

/** Lê o corpo contando os bytes reais; `null` se passar de `maxBytes`. */
export async function readBodyLimited(
  request: Request,
  maxBytes: number,
): Promise<Uint8Array | null> {
  if (Number(request.headers.get("content-length") ?? "0") > maxBytes) return null;
  if (!request.body) return new Uint8Array(0);

  const chunks: Uint8Array[] = [];
  let total = 0;
  const reader = (request.body as ReadableStream<Uint8Array>).getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > maxBytes) {
      await reader.cancel();
      return null;
    }
    chunks.push(value);
  }

  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

function hasBytes(data: Uint8Array, offset: number, expected: number[]): boolean {
  return expected.every((byte, i) => data[offset + i] === byte);
}

function ascii(data: Uint8Array, offset: number, length: number): string {
  return String.fromCharCode(...data.subarray(offset, offset + length));
}

function pngDimensions(data: Uint8Array, view: DataView): Dimensions | null {
  const signature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
  if (data.length < 24 || !hasBytes(data, 0, signature) || ascii(data, 12, 4) !== "IHDR") return null;
  return { width: view.getUint32(16), height: view.getUint32(20) };
}

function jpegDimensions(data: Uint8Array, view: DataView): Dimensions | null {
  if (!hasBytes(data, 0, [0xff, 0xd8, 0xff])) return null;
  let pos = 2;
  while (pos + 9 <= data.length) {
    if (data[pos] !== 0xff) return null;
    const marker = data[pos + 1]!;
    if (marker === 0xff) {
      pos += 1; // byte de preenchimento
      continue;
    }
    // SOF0..SOF15, exceto DHT (C4), JPG (C8) e DAC (CC).
    if (marker >= 0xc0 && marker <= 0xcf && ![0xc4, 0xc8, 0xcc].includes(marker)) {
      return { width: view.getUint16(pos + 7), height: view.getUint16(pos + 5) };
    }
    pos += 2 + view.getUint16(pos + 2);
  }
  return null;
}

function webpDimensions(data: Uint8Array, view: DataView): Dimensions | null {
  if (data.length < 30 || ascii(data, 0, 4) !== "RIFF" || ascii(data, 8, 4) !== "WEBP") return null;
  switch (ascii(data, 12, 4)) {
    case "VP8 ":
      if (!hasBytes(data, 23, [0x9d, 0x01, 0x2a])) return null;
      return {
        width: view.getUint16(26, true) & 0x3fff,
        height: view.getUint16(28, true) & 0x3fff,
      };
    case "VP8L": {
      if (data[20] !== 0x2f) return null;
      const bits = view.getUint32(21, true);
      return { width: (bits & 0x3fff) + 1, height: ((bits >>> 14) & 0x3fff) + 1 };
    }
    case "VP8X":
      return {
        width: (view.getUint32(24, true) & 0xffffff) + 1,
        height: (view.getUint32(26, true) >>> 8) + 1,
      };
    default:
      return null;
  }
}

const IMAGE_READERS: Record<string, (data: Uint8Array, view: DataView) => Dimensions | null> = {
  "image/jpeg": jpegDimensions,
  "image/png": pngDimensions,
  "image/webp": webpDimensions,
};

function declaredDimension(request: Request, url: URL, name: "width" | "height"): number | null {
  const raw = request.headers.get(`X-Media-${name}`) ?? url.searchParams.get(name) ?? "";
  if (!/^\d{1,4}$/.test(raw)) return null;
  const value = Number(raw);
  return value >= 1 && value <= MAX_DIMENSION ? value : null;
}

/**
 * Valida a imagem, grava em `media/<id>` e a registra com `register`, que retorna
 * `false` se o usuário foi revogado durante o upload.
 */
export async function uploadMedia(
  request: Request,
  url: URL,
  env: Env,
  register: (media: MediaUpload) => Promise<boolean>,
): Promise<Response> {
  const mime = (request.headers.get("Content-Type") ?? "").trim().toLowerCase();
  const readDimensions = Object.hasOwn(IMAGE_READERS, mime) ? IMAGE_READERS[mime] : undefined;
  if (!readDimensions) return Response.json({ error: "unsupported_media_type" }, { status: 415 });

  const width = declaredDimension(request, url, "width");
  const height = declaredDimension(request, url, "height");
  if (width === null || height === null) {
    return Response.json({ error: "invalid_dimensions" }, { status: 400 });
  }

  const data = await readBodyLimited(request, MAX_MEDIA_BYTES);
  if (!data) return Response.json({ error: "media_too_large" }, { status: 413 });

  const actual = readDimensions(data, new DataView(data.buffer));
  if (!actual) return Response.json({ error: "invalid_image" }, { status: 415 });
  // O valor declarado sozinho não protege de nada: confere com o cabeçalho da imagem.
  // Aceita os lados trocados porque o EXIF pode girar a imagem.
  const matches =
    (actual.width === width && actual.height === height) ||
    (actual.width === height && actual.height === width);
  if (!matches) return Response.json({ error: "dimension_mismatch" }, { status: 400 });

  const mediaId = randomBase64Url(18);
  const key = `media/${mediaId}`;
  await env.MEDIA_BUCKET.put(key, data, { httpMetadata: { contentType: mime } });

  let registered = false;
  try {
    registered = await register({ mediaId, mime, sizeBytes: data.byteLength, width, height });
  } finally {
    if (!registered) await env.MEDIA_BUCKET.delete(key);
  }
  if (!registered) return Response.json({ error: "unauthorized" }, { status: 401 });

  return Response.json(
    { media_id: mediaId, width, height, mime, size_bytes: data.byteLength },
    { status: 201 },
  );
}

/** Só alcança chaves `media/<id>`: o padrão do id não admite `/`, `.` nem `%`. */
export async function downloadMedia(mediaId: string, env: Env): Promise<Response> {
  if (!MEDIA_ID_PATTERN.test(mediaId)) {
    return Response.json({ error: "invalid_media_id" }, { status: 400 });
  }
  const object = await env.MEDIA_BUCKET.get(`media/${mediaId}`);
  if (!object) return Response.json({ error: "media_not_found" }, { status: 404 });

  return new Response(object.body, {
    headers: {
      "Content-Type": object.httpMetadata?.contentType ?? "application/octet-stream",
      "Cache-Control": "private, max-age=31536000, immutable",
      "X-Content-Type-Options": "nosniff",
      "Content-Security-Policy": "default-src 'none'",
    },
  });
}
