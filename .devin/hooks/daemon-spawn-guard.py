#!/usr/bin/env python3
"""PreToolUse hook: refuse dangerous `agentcontrol-daemon` shell spawns.

Incident W1010 (31 déc.) : des workers ont lancé le binaire du démon en
foreground depuis leur shell agent — y compris une instance non isolée —
et leur process agent est mort instantanément. Ce hook est un tripwire
lexical, pas une barrière de sécurité : il bloque les formes directes et
laisse les tests d'intégration lancer leurs instances en interne.

Bloqué :
- invocation de `agentcontrol-daemon` en foreground, sans détachement
  shell réel (`&` ou background hérité) ; `setsid`/`nohup` seuls restent
  des processus foreground — vérifié sur ce shell, ils attendent la fin
  de la commande ;
- invocation avec `--help`/`-h` (le binaire n'a pas d'aide CLI — lire
  AGENTS.md ou la documentation du repo, ne pas « essayer » le binaire) ;
- invocation sans `AGENTCONTROL_HOME` vérifiablement hors de
  `~/.agentcontrol` (et hors du home effectif du démon live) ; les
  chemins relatifs sont rejetés — le cwd effectif du shell n'est pas
  statiquement fiable. Seul `mktemp -d`/`--directory` exact est reconnu
  comme substitution sûre, avec un `TMPDIR` littéral isolé le cas échéant ;
- `pkill`/`killall` à motif large visant daemon/devin/claude.

Autorisé notamment : `cargo test` (ses instances sont internes), les
lectures/grep du binaire, `agentcontrol-daemon mcp-serve` (subcommand
stdio, pas un démarrage de démon), les kills par pid exact, et les spawns
isolés détachés (`AGENTCONTROL_HOME=/tmp/x setsid agentcontrol-daemon
>log 2>&1 &`).

`cargo run` est traité comme un spawn quand sa cible est explicitement
le package/bin daemon ou `crates/daemon/Cargo.toml` ; la forme bare dont
la cible dépend du cwd reste hors de portée statique.

La preuve d'environnement est volontairement straight-line : les valeurs
sont figées au moment de chaque assignment/export, les shells externes
ne voient que les variables exportées (`eval` garde le shell courant),
les quotes simples/échappements ne sont jamais résolus comme des
expansions, et les mutations sous contrôle de flux (`if`, `&&`, pipeline,
subshell) ne comptent pas comme preuve — seul l'inline direct de la
commande daemon reste alors utilisable.

Tripwire : comme les autres hooks du repo, il analyse le texte shell de
façon conservative. Les indirections dynamiques (`xargs`, scripts déjà
écrits sur disque, `python -c`…) restent hors de portée — la règle
AGENTS.md est la norme, ce hook est le filet immédiat.
"""
import json
import os
import re
import shlex
import sys

DAEMON = "agentcontrol-daemon"
DAEMON_HOME = "AGENTCONTROL_HOME"
ASSIGN = re.compile(r"^([A-Za-z_]\w*)=(.*)$")
TRANSPARENT = {
    "then", "do", "else", "elif", "if", "while", "until", "for", "fi",
    "done", "esac", "case", "in", "select", "coproc", "{", "}", "!",
    "time", "exec",
}
SHELLS = {"bash", "sh", "dash", "zsh", "ksh"}
KILL_TOOLS = {"pkill", "killall", "killall5"}
BROAD_KILL = re.compile(r"agentcontrol|daemon|devin|claude", re.I)
# Valeur impossible à prouver : conserve un `$` pour que resolve_value()
# rejette toujours la variable si elle finit dans AGENTCONTROL_HOME.
UNRESOLVABLE = "$<ac-unresolvable>"

HELP_REASON = (
    "Spawn agentcontrol-daemon bloqué : --help/-h n'est pas une aide CLI "
    "sûre — ne jamais invoquer le binaire « pour voir ». La règle repo "
    "(AGENTS.md, Known pitfalls) impose le harnais cargo ou une instance "
    "de test isolée et détachée."
)
FOREGROUND_REASON = (
    "Spawn agentcontrol-daemon bloqué : processus long en foreground ou "
    "sans détachement shell réel (`&` ; `setsid`/`nohup` seuls ne suffisent "
    "pas). Utiliser le harnais cargo, "
    "ou une commande finie du type `AGENTCONTROL_HOME=<racine isolée> "
    "setsid agentcontrol-daemon >log 2>&1 &` avec kill par pid exact."
)
HOME_REASON = (
    "Spawn agentcontrol-daemon bloqué : AGENTCONTROL_HOME absent ou "
    "pointant dans ~/.agentcontrol/le home du démon live. Appliquer une "
    "racine isolée à la commande du démon elle-même."
)
DYNAMIC_HOME_REASON = (
    "Spawn agentcontrol-daemon bloqué : AGENTCONTROL_HOME relatif ou "
    "dynamique non vérifiable par le hook. Utiliser `mktemp -d`, une "
    "valeur littérale absolue isolée, ou une variable assignée/exportée "
    "dans la même commande."
)
KILL_REASON_T = (
    "{tool} à motif large bloqué (daemon/devin/claude) : kill par pid "
    "exact uniquement ; jamais de pkill/killall générique sur les agents "
    "ou le démon."
)


def strip_heredocs(cmd):
    """Drop heredoc bodies so their literal lines aren't scanned as
    commands. Same quote-aware approximation as guard-main-worktree.py."""
    out, pending, quote = [], [], None
    for line in cmd.split("\n"):
        if pending:
            want, dash = pending[0]
            if (line.lstrip("\t") if dash else line) == want:
                pending.pop(0)
            continue
        i, n = 0, len(line)
        while i < n:
            c = line[i]
            if quote:
                if c == quote:
                    quote = None
                elif c == "\\" and quote == '"':
                    i += 1
            elif c in "'\"":
                quote = c
            elif c == "\\":
                i += 1
            elif c == "<":
                if line[i:i + 3] == "<<<":
                    i += 3
                    continue
                m = re.match(
                    r"<<(-?)\s*(?:\\(\w+)|(['\"])([^'\"]*?)\3"
                    r"|([^\s;&|<>()'\"]+))", line[i:])
                if m:
                    pending.append(
                        (m.group(2) or m.group(4) or m.group(5),
                         bool(m.group(1))))
                    i += m.end() - 1
            i += 1
        out.append(line)
    return "\n".join(out)


def read_paren_subst(text, start):
    """Read a command substitution body starting just after `$(` →
    (index after closing paren, body), or None when unterminated."""
    depth = 1
    quote = None
    esc = False
    body = []
    i = start
    while i < len(text):
        c = text[i]
        if esc:
            body.append(c)
            esc = False
        elif c == "\\":
            body.append(c)
            esc = True
        elif quote:
            body.append(c)
            if c == quote:
                quote = None
        elif c in "'\"":
            body.append(c)
            quote = c
        elif c == "(":
            depth += 1
            body.append(c)
        elif c == ")":
            depth -= 1
            if depth == 0:
                return i + 1, "".join(body)
            body.append(c)
        else:
            body.append(c)
        i += 1
    return None


def protect_substitutions(cmd):
    """Replace command substitutions by stable placeholders so shlex
    does not split their inner whitespace. Returns (protected, mapping).
    Substitutions inside single quotes do not execute and stay literal."""
    out = []
    substs = {}
    quote = None
    esc = False
    i = 0
    while i < len(cmd):
        c = cmd[i]
        if esc:
            out.append(c)
            esc = False
        elif c == "\\":
            out.append(c)
            esc = True
        elif quote == "'":
            out.append(c)
            if c == "'":
                quote = None
        elif c in "'\"":
            out.append(c)
            if quote == c:
                quote = None
            elif quote is None:
                quote = c
        elif c == "$" and cmd.startswith("$(", i):
            got = read_paren_subst(cmd, i + 2)
            if got is None:
                out.append(c)
            else:
                end, body = got
                key = f"__AC_SUBST_{len(substs)}__"
                substs[key] = body
                out.append(key)
                i = end
                continue
        elif c == "`":
            end = cmd.find("`", i + 1)
            if end < 0:
                out.append(c)
            else:
                key = f"__AC_SUBST_{len(substs)}__"
                substs[key] = cmd[i + 1:end]
                out.append(key)
                i = end
        else:
            out.append(c)
        i += 1
    return "".join(out), substs


def shell_segments(cmd):
    """Split top-level shell text into (segment, terminator), respecting
    quotes and the `>&`/`<&` redirection uses of `&`. Parentheses are
    grouping boundaries; their contents are scanned as segments too."""
    segs = []
    buf = []
    quote = None
    esc = False
    i = 0

    def flush(term):
        text = "".join(buf).strip()
        buf.clear()
        if text:
            segs.append((text, term))

    while i < len(cmd):
        c = cmd[i]
        if esc:
            buf.append(c)
            esc = False
        elif c == "\\":
            buf.append(c)
            esc = True
        elif quote:
            buf.append(c)
            if c == quote:
                quote = None
        elif c in "'\"":
            buf.append(c)
            quote = c
        elif cmd.startswith("&&", i) or cmd.startswith("||", i):
            flush(cmd[i:i + 2])
            i += 1
        elif c == "&":
            prev = buf[-1] if buf else ""
            nxt = cmd[i + 1] if i + 1 < len(cmd) else ""
            if prev in (">", "<") or nxt == ">":
                buf.append(c)
            else:
                flush("&")
        elif c in ";|()\n":
            flush(c)
        elif c == "#" and not buf:
            end = cmd.find("\n", i)
            if end < 0:
                break
            i = end - 1
        else:
            buf.append(c)
        i += 1
    flush("")
    return segs


def clean_redirections(toks):
    """Remove shell redirection tokens and their targets."""
    out = []
    skip = False
    exact_with_target = {">", ">>", "<", "&>", "&>>"}
    for t in toks:
        if skip:
            skip = False
            continue
        m = re.fullmatch(r"(\d*)(>>?|<|>&\d*|<&\d*|&>>?)(.*)", t)
        if m:
            op, attached = m.group(2), m.group(3)
            if not attached and (op in exact_with_target or re.fullmatch(r"\d*", t)):
                skip = True
            continue
        out.append(t)
    return out


class ShellToken(str):
    """Token text plus an expansion-aware view of the same length.

    `expansion` replaces `$`/`~` by NUL when shell quoting or escaping makes
    them literal at this lexical level. NUL cannot occur in shell text, so
    downstream resolution only expands dollars that are truly active while
    nested shells can still receive the plain `str` text unchanged.
    """

    def __new__(cls, text, expansion):
        obj = str.__new__(cls, text)
        obj.expansion = expansion
        return obj


def shell_tokenize(segment):
    """Small quote-aware lexer for the shell subset scanned by this hook.

    shlex strips quoting without preserving whether a `$`/`~` was active.
    That loss is unsound here: a single-quoted variable must stay a literal,
    cwd-dependent path instead of being resolved as a proof of isolation.
    """
    tokens = []
    buf = []
    exp = []
    quote = None
    started = False
    i = 0
    n = len(segment)

    def append(c, expansion_active=True):
        buf.append(c)
        if c in "$~" and not expansion_active:
            exp.append("\0")
        else:
            exp.append(c)

    def finish():
        nonlocal buf, exp, started
        if started or buf:
            tokens.append(ShellToken("".join(buf), "".join(exp)))
        buf = []
        exp = []
        started = False

    while i < n:
        c = segment[i]
        if quote == "'":
            if c == "'":
                quote = None
            else:
                append(c, expansion_active=False)
            i += 1
            continue
        if c == "\\":
            started = True
            if i + 1 >= n:
                append(c, expansion_active=False)
                i += 1
                continue
            nxt = segment[i + 1]
            if quote == '"' and nxt not in '$`"\\\n':
                append(c)
                i += 1
                continue
            if nxt == "\n":
                i += 2
                continue
            append(nxt, expansion_active=False)
            i += 2
            continue
        if quote == '"':
            if c == '"':
                quote = None
            else:
                append(c, expansion_active=(c == "$"))
            i += 1
            continue

        # Unquoted text.
        if c in " \t":
            finish()
            i += 1
            continue
        if c in "'\"":
            started = True
            quote = c
            i += 1
            continue
        started = True
        if c == "~":
            active = len(buf) == 0 or (buf and buf[-1] in "=:")
            append(c, expansion_active=active)
        else:
            append(c, expansion_active=True)
        i += 1

    if quote is not None:
        return []
    finish()
    return clean_redirections(tokens)


def assignment(token):
    text = str(token)
    m = ASSIGN.fullmatch(text)
    if not m:
        return None
    expansion = getattr(token, "expansion", text)
    prefix = len(m.group(1)) + 1
    return m.group(1), expansion[prefix:]


def parse_invocation(toks):
    """Skip assignments and benign wrappers → dict describing the real
    command index and env overlay. Detachment itself comes only from the
    shell background operator: `setsid` and `nohup` are transparent wrappers
    here because they do not make a foreground command finite by themselves."""
    overlay = {}
    removed = set()
    clear_env = False
    i = 0
    n = len(toks)
    wrapper_value_opts = {
        "sudo": {"-u", "-g", "-h", "-p", "-C", "-T", "-D", "-r", "-t"},
        "doas": {"-u"},
        "nice": {"-n"},
        "stdbuf": {"-i", "-o", "-e"},
    }
    while i < n:
        token = toks[i]
        base = os.path.basename(token)
        if token in TRANSPARENT:
            i += 1
            continue
        got = assignment(token)
        if got:
            overlay[got[0]] = got[1]
            i += 1
            continue
        if base == "env":
            i += 1
            while i < n:
                t = toks[i]
                got = assignment(t)
                if got:
                    overlay[got[0]] = got[1]
                    i += 1
                    continue
                if t in ("-i", "--ignore-environment"):
                    clear_env = True
                    i += 1
                    continue
                if t in ("-u", "--unset"):
                    if i + 1 < n:
                        removed.add(toks[i + 1])
                    i += 2
                    continue
                if t.startswith("--unset="):
                    removed.add(t.split("=", 1)[1])
                    i += 1
                    continue
                if t.startswith("-") and t not in ("-", "--"):
                    i += 1
                    continue
                break
            continue
        if base in ("setsid", "nohup"):
            i += 1
            while i < n and toks[i].startswith("-") and toks[i] not in ("-", "--"):
                i += 1
            if i < n and toks[i] == "--":
                i += 1
            continue
        if base in ("command", "builtin"):
            i += 1
            continue
        if base == "timeout":
            i += 1
            while i < n and toks[i].startswith("-") and toks[i] not in ("-", "--"):
                # Options with separate values used by coreutils timeout.
                if toks[i] in ("-k", "--kill-after", "-s", "--signal"):
                    i += 2
                else:
                    i += 1
            if i < n:
                i += 1  # duration
            continue
        if base in wrapper_value_opts or base in ("time",):
            vals = wrapper_value_opts.get(base, set())
            i += 1
            while i < n:
                t = toks[i]
                if t in vals:
                    i += 2
                    continue
                if t.startswith("-") and t not in ("-", "--"):
                    i += 1
                    continue
                break
            continue
        break
    return {
        "index": i,
        "overlay": overlay,
        "removed": removed,
        "clear_env": clear_env,
    }


def nested_script(toks, index):
    """(script, same_shell) for eval/nested shells, else None."""
    if index >= len(toks):
        return None
    base = os.path.basename(toks[index])
    if base == "eval":
        script = " ".join(toks[index + 1:])
        return (script, True) if script else None
    if base not in SHELLS:
        return None
    for j in range(index + 1, len(toks) - 1):
        t = toks[j]
        if t == "-c" or (t.startswith("-") and not t.startswith("--") and "c" in t[1:]):
            return toks[j + 1], False
        if not t.startswith("-"):
            break
    return None


def expand_user_home(value, env):
    if value == "~" or value.startswith("~/"):
        home = env.get("HOME") or os.path.expanduser("~")
        return home + value[1:]
    return os.path.expanduser(value)


def static_literal_path(value, env):
    """Absolute literal path usable in a proof, else None."""
    if not value or "$" in value or "`" in value or "__AC_SUBST_" in value:
        return None
    value = expand_user_home(value, env)
    if not os.path.isabs(value):
        return None
    return value


def subst_replacement(body, shell_vars, env, base_env):
    """Statically safe replacement for a command substitution, or None
    when the hook cannot prove that it denotes an isolated temporary dir.

    Only the exact forms `mktemp -d` / `mktemp --directory` are trusted.
    Templates, additional options, redirections and sequences are all
    unverifiable: the small convenience of recognizing them is not worth
    reimplementing GNU mktemp semantics in this hook. Because even the
    bare form honors TMPDIR, a non-default TMPDIR must itself be an
    absolute literal outside the forbidden daemon homes.
    """
    try:
        toks = shlex.split(body.strip(), posix=True)
    except ValueError:
        return None
    if len(toks) != 2 or os.path.basename(toks[0]) != "mktemp" \
            or toks[1] not in ("-d", "--directory"):
        return None

    raw_tmpdir = shell_vars.get("TMPDIR", env.get("TMPDIR"))
    if raw_tmpdir is None or raw_tmpdir == "":
        outdir = "/tmp"
    else:
        outdir = static_literal_path(raw_tmpdir, env)
        if outdir is None:
            return None
    if forbidden_home(outdir, base_env):
        return None
    return os.path.join(norm_path(outdir), "ac-mktemp-isolated")


VARIABLE = re.compile(r"\$(?:([A-Za-z_]\w*)|\{([A-Za-z_]\w*)(?::-([^}]*))?\})")


def resolve_value(value, shell_vars, env, substs, depth=0, seen=None,
                 base_env=None):
    """Resolve placeholders, shell variables, ~ and static substitutions.
    Returns None when a dynamic part remains unverifiable."""
    if depth > 8:
        return None
    seen = set(seen or ())
    for key, body in substs.items():
        if key in value:
            repl = subst_replacement(body, shell_vars, env, base_env or env)
            if repl is None:
                return None
            value = value.replace(key, repl)

    def lookup(name, default, original):
        if name in seen:
            return None
        raw = shell_vars.get(name, env.get(name))
        if raw is None or raw == "":
            if default is not None:
                return default
            return None
        return resolve_value(raw, shell_vars, env, substs, depth + 1,
                             seen | {name}, base_env=base_env) or original

    changed = True
    while changed:
        changed = False
        missing = []

        def repl(match):
            nonlocal changed
            plain, braced, default = match.groups()
            name = plain or braced
            original = match.group(0)
            got = lookup(name, default, original)
            if got is None:
                missing.append(original)
                return original
            if got != original:
                changed = True
            return got

        value = VARIABLE.sub(repl, value)
        if missing or not changed:
            break
    if "$" in value or "`" in value or "__AC_SUBST_" in value:
        return None
    home_env = dict(env)
    if "HOME" in shell_vars:
        home_env["HOME"] = shell_vars["HOME"]
    value = expand_user_home(value, home_env)
    if "$" in value or "`" in value or "__AC_SUBST_" in value:
        return None
    return value


def freeze_value(raw, shell_vars, env, substs, base_env):
    """Value as expanded by the shell at assignment/invocation time.

    Shell assignments copy the expansion produced when they execute; resolving
    their RHS lazily at daemon invocation would incorrectly use later variable
    mutations. Unproven values stay poisonous instead of falling back to an
    inherited or final value.
    """
    resolved = resolve_value(raw, shell_vars, env, substs, base_env=base_env)
    return resolved if resolved is not None else UNRESOLVABLE


def assign_shell_value(name, raw, shell_vars, exported, substs, live_env):
    frozen = freeze_value(raw, shell_vars, exported, substs, live_env)
    shell_vars[name] = frozen
    # An exported shell variable is a single binding: a later assignment
    # updates the environment seen by children too. `exported` also doubles
    # as the set of export marks; valueless `export x` is represented by "".
    if name in exported:
        exported[name] = frozen


VARREF = re.compile(r"\$([A-Za-z_]\w*)|\$\{([A-Za-z_]\w*)")


def freeze_invocation(inv, shell_vars, exported, substs, live_env):
    """Freeze env overlays when the analyzed simple command starts.

    References to names also assigned in the same overlay are deliberately
    rejected: prefix assignments and `env` operands have different expansion
    semantics, and a lexical tripwire should not guess which one applies.
    """
    frozen = dict(inv)
    overlay = {}
    names = set(inv["overlay"])
    for name, raw in inv["overlay"].items():
        refs = {m.group(1) or m.group(2) for m in VARREF.finditer(raw)}
        if refs & names:
            overlay[name] = UNRESOLVABLE
        else:
            overlay[name] = freeze_value(
                raw, shell_vars, exported, substs, live_env)
    frozen["overlay"] = overlay
    return frozen


def norm_path(path):
    path = os.path.normpath(path)
    if not os.path.isabs(path):
        path = os.path.abspath(path)
    return os.path.realpath(path)


def forbidden_home(path, base_env):
    target = norm_path(path)
    homes = {os.path.expanduser("~/.agentcontrol")}
    live = base_env.get("AGENTCONTROL_HOME")
    if live:
        homes.add(expand_user_home(live, base_env))
    for home in homes:
        root = norm_path(home)
        if target == root or target.startswith(root + os.sep):
            return True
    return False


def effective_env(base_env, inv):
    env = {} if inv["clear_env"] else dict(base_env)
    for name in inv["removed"]:
        env.pop(name, None)
    env.update(inv["overlay"])
    return env


def daemon_args_violation(args, terminator, detached, env, shell_vars,
                          substs, base_env):
    if args and args[0] == "mcp-serve":
        return None  # stdio subcommand: no daemon boot, no orphan reconcile
    if "--help" in args or "-h" in args:
        return HELP_REASON
    detached = detached or terminator == "&"
    if not detached:
        return FOREGROUND_REASON
    raw_home = env.get("AGENTCONTROL_HOME")
    if raw_home is None or raw_home.strip() == "":
        return HOME_REASON
    resolved = resolve_value(raw_home, shell_vars, env, substs,
                             base_env=base_env)
    if resolved is None or not os.path.isabs(resolved):
        return DYNAMIC_HOME_REASON
    if forbidden_home(resolved, base_env):
        return HOME_REASON
    return None


def daemon_violation(toks, index, terminator, detached, env, shell_vars,
                     substs, base_env):
    return daemon_args_violation(
        toks[index + 1:], terminator, detached, env, shell_vars, substs,
        base_env)


def cargo_daemon_args(toks, index):
    """Daemon argv passed by an explicit `cargo run` of this package/bin,
    or None when the cargo invocation is not an obvious daemon boot.

    Only explicit targets are recognized (`-p/--package`, `--bin`, or a
    manifest path ending in crates/daemon/Cargo.toml). A bare `cargo run`
    remains out of reach because its meaning depends on the shell cwd.
    `--help` before `--` is cargo's own help and never boots the daemon.
    """
    j = index + 1
    n = len(toks)
    # Cargo global flags/toolchain prefix, enough for common invocations.
    while j < n:
        t = toks[j]
        if t.startswith("+"):
            j += 1
            continue
        if t in ("-q", "--quiet", "-v", "--verbose", "--locked",
                 "--frozen", "--offline"):
            j += 1
            continue
        if t in ("--config", "-Z", "--color"):
            j += 2
            continue
        if t.startswith("-Z") and len(t) > 2:
            j += 1
            continue
        if t.startswith("--config=") or t.startswith("--color="):
            j += 1
            continue
        break
    if j >= n or toks[j] not in ("run", "r"):
        return None

    target = False
    cargo_help = False
    passthrough = []
    args = toks[j + 1:]
    k = 0

    def daemon_manifest(path):
        norm = os.path.normpath(path)
        return norm.endswith(os.path.join("crates", "daemon", "Cargo.toml"))

    while k < len(args):
        arg = args[k]
        if arg == "--":
            passthrough = args[k + 1:]
            break
        if arg in ("--help", "-h"):
            cargo_help = True
        if arg in ("-p", "--package", "--bin"):
            if k + 1 < len(args) and args[k + 1] == DAEMON:
                target = True
            k += 2
            continue
        if arg.startswith("-p") and not arg.startswith("--") and len(arg) > 2:
            if arg[2:] == DAEMON:
                target = True
            k += 1
            continue
        if arg.startswith("--package=") or arg.startswith("--bin="):
            if arg.split("=", 1)[1] == DAEMON:
                target = True
            k += 1
            continue
        if arg == "--manifest-path":
            if k + 1 < len(args) and daemon_manifest(args[k + 1]):
                target = True
            k += 2
            continue
        if arg.startswith("--manifest-path="):
            if daemon_manifest(arg.split("=", 1)[1]):
                target = True
            k += 1
            continue
        k += 1
    if not target or cargo_help:
        return None
    return passthrough


def kill_violation(toks, index):
    tool = os.path.basename(toks[index])
    if tool == "killall5":
        return KILL_REASON_T.format(tool=tool)
    args = toks[index + 1:]
    operands = []
    after_dd = False
    skip_value = False
    # `-F/--pidfile` reste un kill de pids explicitement listés dans un
    # fichier — pas un motif large. Le nom du fichier peut contenir
    # « daemon » sans être un motif processus.
    value_opts = {"-F", "--pidfile"}
    for arg in args:
        if skip_value:
            skip_value = False
            continue
        if arg == "--" and not after_dd:
            after_dd = True
            continue
        if not after_dd and arg in value_opts:
            skip_value = True
            continue
        if not after_dd and arg.startswith("--pidfile="):
            continue
        if not after_dd and arg.startswith("-"):
            continue
        operands.append(arg)
    if any(BROAD_KILL.search(x or "") for x in operands):
        return KILL_REASON_T.format(tool=tool)
    return None


CONTROL_KEYWORDS = {
    "if", "then", "elif", "else", "fi", "while", "until", "for",
    "do", "done", "case", "esac", "select", "coproc",
}
CONTROL_TERMINATORS = {"&&", "||", "|", "|&", "(", ")"}


def env_mutations_provable(segments):
    """Whether straight-line shell env mutations can be trusted as proof.

    This scanner flattens shell control flow. When any branch, pipeline or
    subshell is present, mutations may be conditional or may happen in a
    child process; ignoring all shell-level mutations is conservative and
    avoids turning a merely possible assignment into a proof of isolation.
    Inline assignments on the daemon invocation itself remain usable.
    """
    for segment, terminator in segments:
        if terminator in CONTROL_TERMINATORS:
            return False
        toks = shell_tokenize(segment)
        if toks and toks[0] in CONTROL_KEYWORDS:
            return False
    return True


def scan_command(cmd, env, shell_vars=None, substs=None, inherited_detach=False,
                 depth=0, live_env=None):
    """First violation in a shell command string, or None."""
    if depth > 4:
        return None
    shell_vars = dict(shell_vars or {})
    substs = dict(substs or {})
    protected, found_substs = protect_substitutions(strip_heredocs(cmd))
    substs.update(found_substs)
    # `env` évolue avec les exports de la commande analysée ; `live_env`
    # garde la racine effective du démon au moment de l'appel du hook.
    # Sans cette distinction, `export AGENTCONTROL_HOME=/tmp/x` ferait de
    # /tmp/x le « live home » interdit et bloquerait l'usage légitime.
    live_env = dict(env if live_env is None else live_env)
    exported = dict(env)

    segments = shell_segments(protected)
    mutation_proof = env_mutations_provable(segments)

    for segment, terminator in segments:
        toks = shell_tokenize(segment)
        if not toks:
            continue

        first = os.path.basename(toks[0])
        mutations_persist = mutation_proof and terminator != "&"
        if first in ("export", "readonly", "declare", "local", "typeset"):
            if not mutations_persist:
                continue
            unexport = first == "export" and "-n" in toks[1:]
            positive_export = (first == "export" and not unexport) or "-x" in toks[1:]
            for token in toks[1:]:
                got = assignment(token)
                if got:
                    assign_shell_value(
                        got[0], got[1], shell_vars, exported, substs, live_env)
                    if positive_export:
                        exported[got[0]] = shell_vars[got[0]]
                    elif got[0] == DAEMON_HOME:
                        # Policy is stricter than shell truth here: because
                        # AGENTCONTROL_HOME is normally already exported in an
                        # agent session, a plain reassignment would technically
                        # propagate. The repo rule nevertheless requires an
                        # explicit inline/exported proof; keep the shell value
                        # for a later `export AGENTCONTROL_HOME`, but poison
                        # implicit propagation to children.
                        exported[got[0]] = UNRESOLVABLE
                    continue
                if first == "export" and re.fullmatch(r"[A-Za-z_]\w*", token):
                    if unexport:
                        exported.pop(token, None)
                    else:
                        exported[token] = shell_vars.get(
                            token, exported.get(token, ""))
            continue
        if first == "unset":
            if not mutations_persist:
                continue
            for name in toks[1:]:
                if re.fullmatch(r"[A-Za-z_]\w*", name):
                    shell_vars.pop(name, None)
                    exported.pop(name, None)
            continue
        if all(assignment(t) for t in toks):
            if not mutations_persist:
                continue
            for token in toks:
                got = assignment(token)
                assign_shell_value(
                    got[0], got[1], shell_vars, exported, substs, live_env)
                if got[0] == DAEMON_HOME:
                    exported[got[0]] = UNRESOLVABLE
            continue

        inv = parse_invocation(toks)
        index = inv["index"]
        if index >= len(toks):
            continue
        detached = inherited_detach or terminator == "&"
        inv = freeze_invocation(inv, shell_vars, exported, substs, live_env)
        env_for_cmd = effective_env(exported, inv)

        nested = nested_script(toks, index)
        if nested is not None:
            inner, same_shell = nested
            # eval runs in this shell and sees unexported variables; an
            # external shell only receives the exported environment (already
            # present in env_for_cmd), never the parent's shell-local bindings.
            child_vars = shell_vars if same_shell else {}
            hit = scan_command(inner, env_for_cmd, child_vars, substs,
                               inherited_detach=detached, depth=depth + 1,
                               live_env=live_env)
            if hit:
                return hit
            continue

        exe = os.path.basename(toks[index])
        if exe == DAEMON:
            hit = daemon_violation(
                toks, index, terminator, detached, env_for_cmd, shell_vars,
                substs, live_env)
            if hit:
                return hit
        elif exe == "cargo":
            cargo_args = cargo_daemon_args(toks, index)
            if cargo_args is not None:
                hit = daemon_args_violation(
                    cargo_args, terminator, detached, env_for_cmd,
                    shell_vars, substs, live_env)
                if hit:
                    return hit
        elif exe in KILL_TOOLS:
            hit = kill_violation(toks, index)
            if hit:
                return hit

    # Command substitutions execute too; scan their bodies with the same
    # environment. Their stdout role is irrelevant here — only their
    # side effects matter.
    if depth < 4:
        for body in found_substs.values():
            hit = scan_command(body, exported, shell_vars, substs,
                               inherited_detach=inherited_detach,
                               depth=depth + 1, live_env=live_env)
            if hit:
                return hit
    return None


def violation(command, env=None):
    """Policy violation message for `command`, or None when allowed."""
    base_env = dict(os.environ if env is None else env)
    return scan_command(command, base_env)


def emit_block(tool_name, reason):
    if tool_name == "Bash":  # Claude Code PreToolUse JSON contract
        print(json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            },
            "systemMessage": reason,
        }))
    else:  # Devin/AgentControl hook contract used by this repo
        print(json.dumps({"decision": "block", "reason": reason}))


def main():
    try:
        data = json.load(sys.stdin)
    except Exception:
        return 0
    if data.get("hook_event_name") != "PreToolUse":
        return 0
    ti = data.get("tool_input") or {}
    cmd = " ".join(str(ti.get(k) or "")
                   for k in ("command", "text_input", "bytes_input"))
    cmd = cmd.replace("<CR>", "\n").replace("<LF>", "\n")
    hit = violation(cmd) if cmd.strip() else None
    if hit:
        emit_block(data.get("tool_name") or "", hit)
    return 0


if __name__ == "__main__":
    sys.exit(main())
