import { randomBase64Url } from "./crypto.ts";
import { readBodyLimited } from "./http.ts";
import type { Env, MediaUpload } from "./room_do.ts";

const MAX_MEDIA_BYTES = 8 * 1024 * 1024;
const MAX_AVATAR_BYTES = 1024 * 1024;
const MAX_MEDIA_DIMENSION = 8192;
/** Aparece sempre pequeno: um maior só gastaria memória de quem o decodifica. */
const MAX_AVATAR_DIMENSION = 1024;
const MEDIA_ID_PATTERN = /^[A-Za-z0-9_-]{16,32}$/;

interface Dimensions {
  width: number;
  height: number;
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

function declaredDimension(
  request: Request,
  url: URL,
  name: "width" | "height",
  max: number,
): number | null {
  const raw = request.headers.get(`X-Media-${name}`) ?? url.searchParams.get(name) ?? "";
  if (!/^\d{1,4}$/.test(raw)) return null;
  const value = Number(raw);
  return value >= 1 && value <= max ? value : null;
}

interface UploadedImage {
  data: Uint8Array;
  mime: string;
  width: number;
  height: number;
}

/** Lê e valida a imagem do corpo; devolve a resposta de erro se algo não conferir. */
async function readImage(
  request: Request,
  url: URL,
  maxBytes: number,
  maxDimension: number,
): Promise<UploadedImage | Response> {
  const mime = (request.headers.get("Content-Type") ?? "").trim().toLowerCase();
  const readDimensions = Object.hasOwn(IMAGE_READERS, mime) ? IMAGE_READERS[mime] : undefined;
  if (!readDimensions) return Response.json({ error: "unsupported_media_type" }, { status: 415 });

  const width = declaredDimension(request, url, "width", maxDimension);
  const height = declaredDimension(request, url, "height", maxDimension);
  if (width === null || height === null) {
    return Response.json({ error: "invalid_dimensions" }, { status: 400 });
  }

  const data = await readBodyLimited(request, maxBytes);
  if (!data) return Response.json({ error: "media_too_large" }, { status: 413 });

  const actual = readDimensions(data, new DataView(data.buffer));
  if (!actual) return Response.json({ error: "invalid_image" }, { status: 415 });
  // O valor declarado sozinho não protege de nada: confere com o cabeçalho da imagem.
  // Aceita os lados trocados porque o EXIF pode girar a imagem.
  const matches =
    (actual.width === width && actual.height === height) ||
    (actual.width === height && actual.height === width);
  if (!matches) return Response.json({ error: "dimension_mismatch" }, { status: 400 });

  return { data, mime, width, height };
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
  const image = await readImage(request, url, MAX_MEDIA_BYTES, MAX_MEDIA_DIMENSION);
  if (image instanceof Response) return image;
  const { data, mime, width, height } = image;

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

/**
 * Valida a imagem, grava em `avatars/<id>` e a associa ao usuário com `assign`, que
 * retorna `null` se ele foi revogado durante o upload.
 */
export async function uploadAvatar<T>(
  request: Request,
  url: URL,
  env: Env,
  assign: (avatarId: string) => Promise<T | null>,
): Promise<T | Response> {
  const image = await readImage(request, url, MAX_AVATAR_BYTES, MAX_AVATAR_DIMENSION);
  if (image instanceof Response) return image;

  const avatarId = randomBase64Url(18);
  const key = `avatars/${avatarId}`;
  await env.MEDIA_BUCKET.put(key, image.data, { httpMetadata: { contentType: image.mime } });

  let assigned: T | null = null;
  try {
    assigned = await assign(avatarId);
  } finally {
    if (assigned === null) await env.MEDIA_BUCKET.delete(key);
  }
  return assigned ?? Response.json({ error: "unauthorized" }, { status: 401 });
}

/** Só alcança chaves `<folder>/<id>`: o padrão do id não admite `/`, `.` nem `%`. */
export async function downloadImage(
  folder: "media" | "avatars",
  id: string,
  env: Env,
): Promise<Response> {
  const kind = folder === "media" ? "media" : "avatar";
  if (!MEDIA_ID_PATTERN.test(id)) {
    return Response.json({ error: `invalid_${kind}_id` }, { status: 400 });
  }
  const object = await env.MEDIA_BUCKET.get(`${folder}/${id}`);
  if (!object) return Response.json({ error: `${kind}_not_found` }, { status: 404 });

  return new Response(object.body, {
    headers: {
      "Content-Type": object.httpMetadata?.contentType ?? "application/octet-stream",
      "Cache-Control": "private, max-age=31536000, immutable",
      "X-Content-Type-Options": "nosniff",
      "Content-Security-Policy": "default-src 'none'",
    },
  });
}
