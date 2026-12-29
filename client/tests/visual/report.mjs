// Rapport d'un contrôle visuel : report.md (worker, corps de PR) et
// report.html (relecture humaine, avant/après et boîtes dessinées). Les
// deux dérivent de findings.json — rien n'y est décidé.
const TITLE = { ok: "rien d'introduit de grave", echec: "défauts introduits", incomplet: "couverture incomplète" };
const MARK = { ok: "✅", echec: "❌", incomplet: "⚠️" };
const box = (b) => (b ? `x ${b.x}, y ${b.y}, ${b.w}×${b.h}` : "—");
const plural = (n, s) => `${n} ${s}${n > 1 ? "s" : ""}`;
const UNSURE = (f) => (f.origin === "indetermine" ? " · origine indéterminée, pas d'image de référence" : "");
/** Ce qui demande une action, puis le reste. En audit rien ne bloque : la
 *  gravité seule sépare. */
const primary = (r) => r.findings.filter((f) => (r.base ? f.blocking : f.severity !== "mineur"));
const secondary = (r) => r.findings.filter((f) => f.origin !== "preexistant" && !primary(r).includes(f));
const heading = (r) => (r.base ? `Contrôle visuel : ${TITLE[r.verdict]}`
  : `Audit visuel : ${plural(r.findings.length, "constat")}${r.gaps.length ? ", couverture incomplète" : ""}`);

function summary(r) {
  const s = r.stats;
  const parts = [plural(s.captured, "écran capturé").replace("écran capturés", "écrans capturés")];
  if (r.base) parts.push(`${s.changed} modifié${s.changed > 1 ? "s" : ""}`, ...(s.added ? [`${s.added} nouveau${s.added > 1 ? "x" : ""}`] : []));
  if (!r.judge) parts.push("juge vision désactivé");
  else if (!r.judge.calls && !r.judge.cached) parts.push("aucun écran à juger");
  else parts.push(`${s.judged} jugé${s.judged > 1 ? "s" : ""}${s.covered ? ` (+${s.covered} couverts par un écran identique)` : ""}`,
    `${r.judge.model}, ${plural(r.judge.calls, "appel")}${r.judge.cached ? ` + ${r.judge.cached} en cache` : ""}, ≈ ${r.judge.cost_usd.toFixed(2)} $ équivalent API`);
  return parts.join(" · ");
}

export function markdown(r) {
  const out = [`# ${r.base ? `${MARK[r.verdict]} ` : ""}${heading(r)}`, ""];
  out.push(r.base ? `Base \`${r.base.slice(0, 8)}\` → HEAD \`${r.head.slice(0, 8)}\`${r.dirty ? " + modifications locales" : ""}`
    : `Audit de \`${r.head.slice(0, 8)}\`${r.dirty ? " + modifications locales" : ""}, sans comparaison`, "", summary(r), "");
  const item = (f) => [
    `### [${f.severity} · ${f.category}] ${f.title}`, "",
    `- **Écran** : \`${f.capture}\`${f.also.length ? ` (aussi : ${f.also.slice(0, 4).map((k) => `\`${k}\``).join(", ")}${f.also.length > 4 ? `, +${f.also.length - 4}` : ""})` : ""}`,
    `- **Où** : ${f.selector ? `\`${f.selector}\`` : "élément non identifié"}${f.text ? ` « ${f.text} »` : ""} — ${box(f.box)}`,
    `- **Constat** : ${f.observed}`,
    `- **Preuve** : ${f.crop ? `\`${f.crop}\`` : "—"} · source ${f.source}, confiance ${f.confidence.toFixed(2)}${UNSURE(f)}${f.grounded ? "" : " · texte cité introuvable dans la page"} · \`${f.id}\``, ""];
  const line = (f) => `- [${f.severity} · ${f.category}] ${f.title} — \`${f.selector ?? "?"}\`, \`${f.capture}\`${f.also.length ? ` +${f.also.length}` : ""}` +
    `${f.source === "dom" ? "" : ` : ${f.observed}`}${UNSURE(f)} (\`${f.id}\`)`;
  const brief = (title, list, max) => {
    if (!list.length) return;
    out.push(`## ${title}`, "", ...list.slice(0, max).map(line));
    if (list.length > max) out.push(`- … et ${list.length - max} autres, voir findings.json`);
    out.push("");
  };
  if (r.gaps.length) {
    out.push("## Non couvert", "", ...r.gaps.map((g) => `- \`${g.capture}\` — ${g.reason}`), "");
  }
  if (r.added.length)
    out.push("## Nouveaux écrans, jugés en entier", "", ...r.added.map((k) => `- \`${k}\``), "");
  const fix = primary(r);
  if (fix.length) out.push(r.base ? "## À corriger" : "## Bloquants et majeurs", "", ...fix.flatMap(item));
  brief(r.base ? "À vérifier" : "Mineurs", secondary(r), 30);
  brief("Déjà présent avant", r.findings.filter((f) => f.origin === "preexistant"), 8);
  if (r.base && r.screens.length) {
    out.push("## Changements vus", "", "| Écran | Contextes | Ce qui a changé |", "| --- | --- | --- |",
      ...r.screens.map((s) => `| ${s.title} | ${s.contexts.join(", ")} | ${(s.change || "—").replace(/\|/g, "\\|")} |`), "");
  }
  return out.join("\n");
}

const esc = (s) => String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

export function html(r) {
  // Boîte en % de la vue : l'image se redimensionne, le cadre suit.
  const frame = (f) => {
    const v = r.views[f.capture];
    return f.box && v ? `<i class="bx" style="left:${f.box.x / v.w * 100}%;top:${f.box.y / v.h * 100}%;width:${f.box.w / v.w * 100}%;height:${f.box.h / v.h * 100}%"></i>` : "";
  };
  const shot = (src, label, over = "") => `<figure><figcaption>${label}</figcaption><a href="${esc(src)}"><span class="im"><img loading="lazy" src="${esc(src)}" alt="">${over}</span></a></figure>`;
  const card = (f) => `<article class="${f.severity}${f.blocking ? " blk" : ""}">
<h3><b>${f.severity}</b> ${esc(f.title)}</h3>
<p>${esc(f.observed)}</p>
<p class="m">${esc(f.capture)}${f.also.length ? ` <span title="${esc(f.also.join("\n"))}">+${f.also.length}</span>` : ""} · ${f.category} · ${f.origin} · ${f.source} ${f.confidence.toFixed(2)}${f.grounded ? "" : " · texte non retrouvé"}<br><code>${esc(f.selector ?? "—")}</code> ${box(f.box)} · <code>${f.id}</code></p>
<div class="crops">${f.crop_before ? shot(f.crop_before, "avant") : ""}${f.crop ? shot(f.crop, r.base ? "après" : "détail") : ""}</div>
<details><summary>Écran entier</summary><div class="full">${r.before.includes(f.capture) ? shot(`before/${f.file}`, "avant") : ""}${shot(`after/${f.file}`, r.base ? "après" : "capture", frame(f))}</div></details></article>`;
  const group = (t, l) => (l.length ? `<h2>${t} <span>${l.length}</span></h2>${l.map(card).join("")}` : "");
  return `<!doctype html><html lang="fr"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${heading(r)}</title><style>
:root{--bg:#101512;--panel:#161c18;--line:#2b362f;--ink:#e7e4da;--dim:#a7ab9f;--accent:#cdb68c;--bad:#e07a6f;--warn:#e2a861;color-scheme:dark}
*{box-sizing:border-box}body{margin:0 auto;max-width:1180px;padding:28px 24px 80px;background:var(--bg);color:var(--ink);font:14px/1.5 ui-sans-serif,system-ui,sans-serif}
h1{font-size:20px;margin:0 0 4px}h1::before{content:"";display:inline-block;width:12px;height:12px;border-radius:99px;margin-right:10px;background:var(--warn)}.v-ok::before{background:#8fbf85}.v-echec::before{background:var(--bad)}h2{font-size:15px;margin:34px 0 10px}h2 span{color:var(--dim);font-weight:400}h3{font-size:14.5px;margin:0 0 6px}
p{margin:0 0 8px}.m{color:var(--dim);font-size:12.5px;overflow-wrap:anywhere}code{font:12px ui-monospace,monospace;color:var(--accent)}
article{background:var(--panel);border:1px solid var(--line);border-radius:8px;padding:16px 18px;margin:0 0 14px}article.blk{border-color:var(--bad)}
article h3 b{font-size:11.5px;font-weight:600;padding:2px 8px;border-radius:99px;margin-right:6px;background:var(--line)}.bloquant h3 b{background:var(--bad);color:#1a0f0d}.majeur h3 b{background:var(--warn);color:#1d1406}
.crops,.full{display:flex;gap:14px;flex-wrap:wrap;align-items:flex-start}figure{margin:0;max-width:100%}.full figure{flex:1 1 420px;min-width:0}figcaption{color:var(--dim);font-size:12px;margin-bottom:4px}
.im{position:relative;display:block}img{display:block;max-width:100%;border:1px solid var(--line);border-radius:6px}.crops img{max-height:340px}
.bx{position:absolute;outline:2px solid var(--bad);outline-offset:3px;border-radius:2px}summary{cursor:pointer;color:var(--dim);font-size:12.5px;margin-top:10px}
table{border-collapse:collapse;width:100%}td,th{text-align:left;vertical-align:top;border-bottom:1px solid var(--line);padding:7px 10px 7px 0}th{color:var(--dim);font-weight:500}ul{padding-left:18px}
</style><h1 class="v-${r.verdict}">${heading(r)}</h1>
<p class="m">${r.base ? `${r.base.slice(0, 8)} → ${r.head.slice(0, 8)}` : `Audit de ${r.head.slice(0, 8)}`}${r.dirty ? " + modifications locales" : ""} · ${esc(r.generated_at)}<br>${esc(summary(r))}</p>
${r.gaps.length ? `<h2>Non couvert <span>${r.gaps.length}</span></h2><ul>${r.gaps.map((g) => `<li><code>${esc(g.capture)}</code> ${esc(g.reason)}</li>`).join("")}</ul>` : ""}
${group(r.base ? "À corriger" : "Bloquants et majeurs", primary(r))}
${group(r.base ? "À vérifier" : "Mineurs", secondary(r))}
${group("Déjà présent avant", r.findings.filter((f) => f.origin === "preexistant"))}
${r.base && r.screens.length ? `<h2>Changements vus <span>${r.screens.length}</span></h2><table><tr><th>Écran<th>Contextes<th>Ce qui a changé${r.screens.map((s) => `<tr><td>${esc(s.title)}<td>${s.links.map((l) => `<a href="after/${esc(l.file)}" style="color:var(--accent)">${esc(l.label)}</a>`).join("<br>")}<td>${esc(s.change || "—")}`).join("")}</table>` : ""}
</html>`;
}
