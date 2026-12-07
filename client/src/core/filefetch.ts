// ---------------------------------------------------------------------------
// Lectures fichiers/blob/query découpées : le démon borne chaque frame
// NDJSON sous proto::MAX_FRAME_BYTES (64 Kio, #415) — les anciens appels
// unitaires (read_file binaire ~2 Mio, get_blob 1 Mio, component_query
// 512 Kio) sont remplacés par des boucles offset/next_offset.
// ---------------------------------------------------------------------------

import { callBg } from "./rpc";
import { b64decode } from "./encoding";

/** Tranche demandée par read_file — le démon borne à DL_CHUNK (~44 Kio)
 *  pour rester sous le cap de frame ; demander plus ne sert à rien. */
const FILE_CHUNK = 44 * 1024;

function concat(parts: Uint8Array[]): Uint8Array {
  const n = parts.reduce((a, p) => a + p.length, 0);
  const out = new Uint8Array(n);
  let i = 0;
  for (const p of parts) {
    out.set(p, i);
    i += p.length;
  }
  return out;
}

export interface FileBytes {
  /** Chemin absolu résolu (1re tranche). */
  path: string;
  /** Taille totale du fichier côté démon. */
  size: number;
  /** Contenu lu, plafonné à `maxBytes`. */
  bytes: Uint8Array;
  /** true = le fichier dépasse maxBytes (bytes est une préfixe). */
  truncated: boolean;
}

/** Lit un fichier par tranches `read_file` (base64) jusqu'à `maxBytes`
 *  ou EOF. `conn`/`sid` figés par l'appelant (cf. downloadEntry). */
export async function readFileBytes(
  sid: string,
  conn: string | undefined,
  path: string,
  maxBytes: number,
): Promise<FileBytes> {
  const parts: Uint8Array[] = [];
  let off = 0;
  let total = Number.POSITIVE_INFINITY;
  let resolved = "";
  // Garde-fou d'itérations : 8192 × 44 Kio ≈ 360 Mio — très au-delà de
  // tout usage réel (aperçu image/PDF bornés bien en dessous).
  for (let i = 0; i < 8192; i++) {
    if (i > 0 && (off >= total || off >= maxBytes)) break;
    const r = await callBg<{
      path?: string;
      offset?: number;
      size?: number;
      data?: string;
      content?: string;
      truncated?: boolean;
    }>("read_file", {
      session: sid,
      conn,
      path,
      // binaire : ignoré par la branche limit (data déjà base64) mais
      // sur un démon d'avant offset/limit il produit {data(b64)} au
      // lieu du {content} texte UTF-8 lossy (#459).
      binary: true,
      offset: off,
      limit: FILE_CHUNK,
    });
    if (resolved === "" && r.path) resolved = r.path;
    // Démon sans read_file chunké (offset/limit ignorés à la
    // désérialisation — #459) : la réponse est la forme legacy
    // {content} texte ou {data(b64), size, truncated} SANS `offset`.
    // La prendre telle quelle — boucler dessus donne NaN et des
    // milliers d'appels identiques.
    if (typeof r.offset !== "number") {
      const raw = r.data != null
        ? b64decode(r.data)
        : new TextEncoder().encode(r.content ?? "");
      const size = typeof r.size === "number" ? r.size : raw.length;
      const cut = raw.length > maxBytes ? raw.subarray(0, maxBytes) : raw;
      return {
        path: r.path ?? path,
        size,
        bytes: cut,
        truncated:
          r.truncated === true || cut.length < size || raw.length > maxBytes,
      };
    }
    total = r.size ?? total;
    const b = b64decode(r.data ?? "");
    parts.push(b);
    off = r.offset + b.length;
    if (!b.length) break;
  }
  const bytes = concat(parts);
  return {
    path: resolved,
    size: total === Number.POSITIVE_INFINITY ? bytes.length : total,
    bytes,
    truncated: bytes.length < (total === Number.POSITIVE_INFINITY ? bytes.length : total),
  };
}

export interface BlobText {
  data: string;
  total: number;
  /** Octets lus côté démon (data est du texte lossy — sa longueur ne
   *  mesure pas la tranche). */
  read: number;
}

/** `get_blob` complet en texte : boucle offset/size — le démon borne
 *  chaque tranche (~24 Kio, BLOB_CHUNK #415). `maxChunks` borne le
 *  travail (défaut ~12 Mio de blob). */
export async function blobAll(
  sid: string,
  conn: string | undefined,
  blob: string,
  maxChunks = 512,
): Promise<BlobText> {
  let out = "";
  let off = 0;
  let read = 0;
  let total = Number.POSITIVE_INFINITY;
  for (let i = 0; i < maxChunks && off < total; i++) {
    const r = await callBg<{ data: string; total: number; size?: number }>(
      "get_blob",
      { session: sid, conn, blob, offset: off, limit: 1 << 20 },
    );
    total = r.total;
    out += r.data;
    const n = r.size ?? r.data.length;
    read += n;
    off += n;
    if (!r.data.length) break;
  }
  return { data: out, total, read };
}

export interface QueryAll {
  code: number | null;
  /** stdout complet décodé UTF-8 (tranches concaténées avant decode). */
  data: string;
  /** stderr (1re tranche seulement), décodé UTF-8 — "" si absent. */
  stderr: string;
  /** true = stdout du process > QUERY_MAX côté démon (sortie incomplète). */
  truncated: boolean;
}

/** `component_query` complet : le démon pagine stdout par tranches
 *  (~40 Kio, #415) via offset/next_offset — chaque appel relance la
 *  query déclarée, d'où la borne d'itérations (64 × 40 Kio = 2,5 Mio,
 *  au-delà de QUERY_MAX=512 Kio de toute façon). */
export async function componentQueryAll(
  conn: string | undefined,
  name: string,
  query: string,
): Promise<QueryAll> {
  const parts: Uint8Array[] = [];
  let stderr = "";
  let code: number | null = null;
  let truncated = false;
  let off = 0;
  const dec = new TextDecoder();
  for (let i = 0; i < 64; i++) {
    const r = await callBg<{
      code?: number | null;
      data?: string;
      offset?: number;
      next_offset?: number | null;
      truncated?: boolean;
      stderr?: string;
    }>("component_query", { name, query, conn, offset: off });
    if (r.code !== undefined) code = r.code;
    truncated = truncated || !!r.truncated;
    if (r.stderr && !stderr) stderr = dec.decode(b64decode(r.stderr));
    parts.push(b64decode(r.data ?? ""));
    const next = r.next_offset;
    if (typeof next === "number" && next > off) {
      off = next;
    } else {
      break;
    }
  }
  return { code, data: dec.decode(concat(parts)), stderr, truncated };
}
