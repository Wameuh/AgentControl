// ---------------------------------------------------------------------------
// Cœur pur de l'estimation `/session-stats` (#556) — sans dépendance UI
// pour rester testable en node (tests/sessionstats-test.mjs). Le rendu
// et le mapping modèle↔catalogue vivent dans sessionstats.ts.
// ---------------------------------------------------------------------------

import type { ModelCostInfo } from "../core/types";

export interface SessionStats {
  /** Nom humain affiché par la commande (« SWE-2.1 Max »). */
  model: string;
  agentMessages?: number;
  input: number;
  cachedInput: number;
  output: number;
}

export interface StatRow {
  cls: "Input" | "Cached input" | "Output";
  tokens: number;
  perM: number;
  subtotal: number;
}

export type Estimate =
  | { kind: "free" }
  | { kind: "priced"; rows: StatRow[]; total: number }
  | { kind: "no_prices" }
  | { kind: "unsupported" };

/** Parse strict de la sortie `/session-stats` (markdown agent_text) :
 *  exige la section « Token Usage » et les trois compteurs + le modèle.
 *  Tout manquant → null (on n'annote jamais sur un texte ambigu). */
export function parseSessionStats(text: string): SessionStats | null {
  if (!/token usage/i.test(text)) return null;
  const field = (label: string): number => {
    const m = new RegExp(
      `^\\s*[-*]?\\s*${label}:\\s*([\\d,]+)\\s*tokens?`,
      "im",
    ).exec(text);
    return m ? Number(m[1].replace(/,/g, "")) : NaN;
  };
  const input = field("Input tokens");
  const cachedInput = field("Cached input tokens");
  const output = field("Output tokens");
  const mm = /^\s*[-*]?\s*Model:\s*`?([^`\n]+)`?\s*$/im.exec(text);
  const model = mm?.[1]?.trim();
  if (
    !model ||
    !Number.isFinite(input) ||
    !Number.isFinite(cachedInput) ||
    !Number.isFinite(output)
  ) {
    return null;
  }
  const am = /^\s*[-*]?\s*Agent messages:\s*([\d,]+)/im.exec(text);
  return {
    model,
    agentMessages: am ? Number(am[1].replace(/,/g, "")) : undefined,
    input,
    cachedInput,
    output,
  };
}

/** Calcule l'estimation depuis les compteurs et le tarif catalogue.
 *  `unsupported` = entrée sans AUCUN champ structuré — démon plus
 *  vieux que l'exposition des tarifs (`free` est toujours sérialisé
 *  par le nouveau démon : son absence est le marqueur fiable).
 *  `no_prices` = entrée catalogue sans les trois tarifs par classe —
 *  jamais de montant partiel inventé. */
export function estimateStats(
  stats: SessionStats,
  cost: ModelCostInfo,
): Estimate {
  if (cost.free === undefined) return { kind: "unsupported" };
  if (cost.free) return { kind: "free" };
  const { input_per_mtok: i, cached_input_per_mtok: c, output_per_mtok: o } = cost;
  if (i == null || c == null || o == null) return { kind: "no_prices" };
  const row = (cls: StatRow["cls"], tokens: number, perM: number): StatRow => ({
    cls,
    tokens,
    perM,
    subtotal: (tokens / 1e6) * perM,
  });
  const rows = [
    row("Input", stats.input, i),
    row("Cached input", stats.cachedInput, c),
    row("Output", stats.output, o),
  ];
  return { kind: "priced", rows, total: rows.reduce((a, r) => a + r.subtotal, 0) };
}
