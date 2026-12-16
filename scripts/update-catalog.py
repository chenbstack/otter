#!/usr/bin/env python3
"""刷新 apps/catalog.json 里每个 Docker Hub 应用的内置版本列表(fallback)和 updated 日期。

规则和客户端 appstore::select_versions 一致:按 match 过滤、去掉 extra、按版本号从新到旧排序、取前 30 个。
由 .github/workflows/update-catalog.yml 每天跑一次;本地也可以直接运行。取不到的应用保持原样。
"""
import datetime
import json
import os
import re
import subprocess
import sys
import urllib.parse
import urllib.request

PATH = "apps/catalog.json"
KEEP = 30


def github_token():
    tok = os.environ.get("GITHUB_TOKEN", "").strip()
    if tok:
        return tok
    try:
        out = subprocess.check_output(["gh", "auth", "token"], stderr=subprocess.DEVNULL, text=True, timeout=5).strip()
        if out:
            return out
    except Exception:
        pass
    return ""


def fetch_github_stars(repo_url, token):
    m = re.match(r"^https?://github\.com/([^/]+)/([^/#?]+)", (repo_url or "").strip())
    if not m:
        return None
    owner, repo = m.group(1), m.group(2).removesuffix(".git")
    url = f"https://api.github.com/repos/{owner}/{repo}"
    headers = {"User-Agent": "otter-catalog", "Accept": "application/vnd.github+json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req, timeout=20) as r:
        return int(json.load(r).get("stargazers_count", 0))


def fetch(repo, search, page):
    q = {"page_size": 100, "ordering": "last_updated", "page": page}
    if search:
        q["name"] = search
    url = f"https://hub.docker.com/v2/repositories/{repo}/tags?" + urllib.parse.urlencode(q)
    req = urllib.request.Request(url, headers={"User-Agent": "otter-catalog"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return [x["name"] for x in json.load(r).get("results", [])]


def key(tag):
    return [int(n) for n in re.findall(r"\d+", tag)]


def main():
    with open(PATH, encoding="utf-8") as f:
        cat = json.load(f)
    token = github_token()
    stars_only = "--stars-only" in sys.argv
    changed = False
    for app in cat["apps"]:
        if not stars_only:
            v = app["versions"]
            if v.get("source") == "dockerhub":
                names = []
                ok = True
                try:
                    for p in range(1, (v.get("pages") or 1) + 1):
                        got = fetch(v["repo"], v.get("search"), p)
                        names += got
                        if len(got) < 100:
                            break
                except Exception as e:
                    print(f"{app['id']}: 取不到,保持原样 ({e})", file=sys.stderr)
                    ok = False
                if ok:
                    rx = re.compile(v["match"])
                    extra = set(v.get("extra", []))
                    # 新取到的和原来的合并,避免 Hub 这次恰好少返回几个就丢版本
                    pool = {n for n in names + v.get("fallback", []) if rx.search(n) and n not in extra}
                    new = sorted(pool, key=lambda t: (key(t), t), reverse=True)[:KEEP]
                    if new and new != v.get("fallback"):
                        print(f"{app['id']}: {v.get('fallback', [])[:1]} → {new[:1]}")
                        v["fallback"] = new
                        changed = True
        repo_url = app.get("repo")
        if repo_url:
            try:
                stars = fetch_github_stars(repo_url, token)
                if stars is not None and stars > 0:
                    old = int(app.get("stars") or 0)
                    # 首次写入或变化超过 1% / 50 时更新,避免微小波动每天触发无意义 commit
                    if old == 0 or abs(stars - old) >= max(50, old // 100):
                        print(f"{app['id']} stars: {old} → {stars}")
                        app["stars"] = stars
                        changed = True
            except Exception as e:
                print(f"{app['id']} stars: 取不到 ({e})", file=sys.stderr)
    if changed:
        cat["updated"] = datetime.date.today().isoformat()
        with open(PATH, "w", encoding="utf-8") as f:
            json.dump(cat, f, ensure_ascii=False, indent=2)
            f.write("\n")
    print("已更新" if changed else "没有变化")


if __name__ == "__main__":
    main()
