// ---------------------------------------------------------------------------
// Queue brute des derniers events par session — filet de secours du stash
// DOM : expiré/évincé → la réouverture réaffiche la queue instantanément,
// puis subscribe(after_seq) rejoue le trou borné. Alimentée par le rendu
// live (push) ET par le prefetch d'arrière-plan (merge) — les sessions
// jamais visitées ont ainsi une queue fraîche au premier switch (#419).
// ---------------------------------------------------------------------------

import type { AcEvent } from "../core/types";

export const TAIL_KEEP = 50; // derniers events gardés par session
export const TAIL_MAX = 12; // sessions distinctes gardées (LRU)

export interface TailEntry {
  conn: string;
  evs: AcEvent[];
  /** Session native au moment des events — un reset de journal
   *  (/clear, /new, rebind) en crée une nouvelle → l'entrée devient
   *  invalide. */
  nativeId?: string;
  /** Entrée née du prefetch (jamais rendue) : à l'ouverture on rend la
   *  queue puis on complète la fenêtre d'historique en arrière-plan. */
  prefetchOnly?: boolean;
  /** Octets de la dernière page fusionnée (prefetch) — estimation du
   *  coût du prochain fetch pour le budget adaptatif (#565). */
  rxBytes?: number;
  ts: number;
}

const connKey = (conn?: string) => conn || "default";

export class TailCache {
  private map = new Map<string, TailEntry>();

  /** Entrée exploitable — le hit touche la LRU. */
  get(id: string): TailEntry | undefined {
    const t = this.map.get(id);
    if (!t) return undefined;
    this.map.delete(id);
    this.map.set(id, t);
    return t;
  }

  /** Lecture sans toucher la LRU — sonde de priorité du prefetch
   *  (#565) : « session proche du switch » sans récompenser la
   *  fraîcheur par un hit. */
  peek(id: string): TailEntry | undefined {
    return this.map.get(id);
  }

  private touch(id: string, t: TailEntry) {
    this.map.delete(id);
    this.map.set(id, t);
    while (this.map.size > TAIL_MAX) {
      this.map.delete(this.map.keys().next().value!);
    }
  }

  /** Fusionne une page d'events dans la queue (prefetch borné) : triée,
   *  dédupliquée par seq, keep last TAIL_KEEP. `prefetchOnly` reste vrai
   *  tant que la queue n'a jamais été rendue — un push live la fait
   *  passer à false (l'entrée devient une queue « vécue »). */
  merge(
    id: string,
    conn: string,
    evs: AcEvent[],
    nativeId?: string,
    rxBytes?: number,
  ): void {
    if (!evs.length) return;
    let t = this.map.get(id);
    const fresh = !t || !t.evs.length;
    if (!t) {
      t = { conn: connKey(conn), evs: [], prefetchOnly: true, ts: Date.now() };
    }
    this.touch(id, t);
    t.conn = connKey(conn);
    t.ts = Date.now();
    if (rxBytes != null) t.rxBytes = rxBytes;
    // Nouveau cycle natif : les seqs repartent à 1 — l'ancienne queue
    // ne doit pas fusionner avec le nouveau journal.
    if (t.nativeId && nativeId && t.nativeId !== nativeId) {
      t.evs = [];
      t.prefetchOnly = true;
    }
    t.nativeId = nativeId ?? t.nativeId;
    const bySeq = new Map<number, AcEvent>();
    for (const ev of [...t.evs, ...evs]) bySeq.set(ev.seq, ev);
    t.evs = [...bySeq.values()].sort((a, b) => a.seq - b.seq);
    if (t.evs.length > TAIL_KEEP) t.evs = t.evs.slice(-TAIL_KEEP);
    // Une entrée préexistante alimentée par le rendu live (prefetchOnly
    // false) le reste : le prefetch ne la « re-naît » pas.
    if (fresh) t.prefetchOnly = true;
  }

  /** Ajoute un event rendu (live/replay/page) — dédup par seq, insertion
   *  triée pour les resyncs hors-ordre, LRU bornée à TAIL_MAX. */
  push(id: string, conn: string, ev: AcEvent, nativeId?: string): void {
    let t = this.map.get(id);
    if (!t) {
      t = { conn: connKey(conn), evs: [], prefetchOnly: false, ts: Date.now() };
    }
    this.touch(id, t);
    t.conn = connKey(conn);
    t.ts = Date.now();
    t.nativeId = nativeId ?? t.nativeId;
    t.prefetchOnly = false;
    const evs = t.evs;
    // Insertion triée : un replay hors-ordre (resync) prend sa place au
    // lieu d'être droppé ; un seq déjà présent est ignoré. Les resets de
    // cycle ne passent pas par ici — session_cleared vide l'entrée via
    // dropConv.
    let i = evs.length;
    while (i > 0 && evs[i - 1].seq > ev.seq) i--;
    // i pointe après le dernier élément ≤ ev.seq : le doublon éventuel
    // est en i-1 (evs[i] est le premier strictement > ev.seq).
    if (i > 0 && evs[i - 1].seq === ev.seq) return;
    evs.splice(i, 0, ev);
    if (evs.length > TAIL_KEEP) evs.splice(0, evs.length - TAIL_KEEP);
  }

  delete(id: string): void {
    this.map.delete(id);
  }

  /** Purge les queues d'une connexion. */
  deleteConn(conn: string): void {
    const k = connKey(conn);
    for (const [id, t] of this.map) {
      if (t.conn === k) this.map.delete(id);
    }
  }
}
