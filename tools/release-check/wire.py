"""Client minimal du protocole NDJSON du démon (unix, TCP, auth, pushes).

Il ne remplace pas les vrais clients : les scénarios mixtes passent par
`acctl` et la SPA. Il sert à piloter, à relire l'état, et à mesurer la
taille RÉELLE des trames, ce qu'aucun client n'expose.
"""
from __future__ import annotations

import json
import socket
import threading
import time
from pathlib import Path
from typing import Any, Callable

MAX_FRAME = 64 * 1024          # proto::MAX_FRAME_BYTES
LEGACY_FRAME = 8 * 1024 * 1024  # plafond des clients sans niveau de protocole

# Niveau de protocole d'un client à jour (ClientIdentity.proto).
CURRENT = {"kind": "release-check", "version": "0", "platform": "linux", "proto": 5}


class RpcError(RuntimeError):
    """Réponse `ok: false` du démon."""


class Closed(RuntimeError):
    """Connexion fermée par le démon."""


class Wire:
    """Une connexion. `identity=None` reproduit un client v0.10.3, qui
    n'annonce ni identité ni niveau de protocole."""

    def __init__(self, *, unix: Path | None = None, port: int | None = None,
                 token: str | None = None, identity: dict | None = CURRENT,
                 timeout: float = 30):
        if unix is not None:
            self.sock = socket.socket(socket.AF_UNIX)
            self.sock.settimeout(timeout)
            self.sock.connect(str(unix))
        else:
            self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        self.sock.settimeout(None)
        self.f = self.sock.makefile("rwb")
        self.identity = identity
        self.timeout = timeout
        self.frames: dict[str, int] = {}   # requête -> plus grosse trame reçue
        self.max_push = 0
        self.pushes: list[dict] = []
        self.on_push: Callable[[dict], None] | None = None
        self.closed = threading.Event()
        self._n = 0
        self._lock = threading.Lock()
        self._cv = threading.Condition()
        self._replies: dict[int, tuple[dict, int]] = {}
        threading.Thread(target=self._read, daemon=True).start()
        if token is not None:
            self.call("auth", token=token)

    def _read(self) -> None:
        try:
            for line in self.f:
                msg = json.loads(line)
                with self._cv:
                    if "push" in msg:
                        self.max_push = max(self.max_push, len(line))
                        self.pushes.append(msg)
                        if self.on_push:
                            self.on_push(msg)
                    else:
                        self._replies[msg.get("id", 0)] = (msg, len(line))
                    self._cv.notify_all()
        except (OSError, ValueError):
            pass
        finally:
            self.closed.set()
            with self._cv:
                self._cv.notify_all()

    def raw(self, req: str, timeout: float | None = None, **params: Any) -> dict:
        """Envoie une requête et rend la réponse brute, succès ou erreur."""
        with self._lock:
            self._n += 1
            rid = self._n
            body = {"id": rid, "req": req, **params}
            if self.identity:
                body["client"] = self.identity
            try:
                self.f.write((json.dumps(body) + "\n").encode())
                self.f.flush()
            except OSError as e:
                raise Closed(f"{req}: {e}") from e
        limit = time.monotonic() + (timeout or self.timeout)
        with self._cv:
            while rid not in self._replies:
                if self.closed.is_set():
                    # Refus avant auth : le démon répond id=0 puis ferme.
                    early = self._replies.pop(0, None)
                    if early:
                        return early[0]
                    raise Closed(f"{req}: connexion fermée par le démon")
                left = limit - time.monotonic()
                if left <= 0:
                    raise TimeoutError(f"{req}: aucune réponse")
                self._cv.wait(left)
            msg, size = self._replies.pop(rid)
        self.frames[req] = max(self.frames.get(req, 0), size)
        return msg

    def call(self, req: str, timeout: float | None = None, **params: Any) -> Any:
        r = self.raw(req, timeout, **params)
        if not r.get("ok"):
            raise RpcError(f"{req}: {r.get('error')}")
        return r.get("result")

    def close(self) -> None:
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.sock.close()

    def __enter__(self) -> "Wire":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    # --- lectures composées -------------------------------------------------

    def sessions(self) -> list[dict]:
        return self.paged("list_sessions_page", "sessions")

    def paged(self, req: str, key: str, **params: Any) -> list[dict]:
        """Concatène une RPC paginée par `offset`/`next_offset` (null = fin)."""
        out: list[dict] = []
        offset: int | None = 0
        while offset is not None:
            page = self.call(req, offset=offset, **params)
            out += page[key]
            offset = page.get("next_offset")
        return out

    def events(self, sid: str, after: int = 0, page: int = 500) -> list[dict]:
        """Journal complet après `after`, en avançant par `after_seq`."""
        out: list[dict] = []
        while True:
            r = self.call("events", session=sid, after_seq=after, limit=page)
            evs = r["events"]
            out += evs
            last = evs[-1]["seq"] if evs else after
            if not evs or last >= r["last_seq"]:
                return out
            after = last

    def state(self, sid: str) -> str:
        return self.call("session_info", session=sid)["meta"]["state"]

    def wait_state(self, sid: str, *want: str, timeout: float = 30) -> str:
        st = ""
        limit = time.monotonic() + timeout
        while time.monotonic() < limit:
            st = self.state(sid)
            if st in want:
                return st
            time.sleep(0.05)
        raise TimeoutError(f"{sid}: état {st!r}, attendu {want}")
