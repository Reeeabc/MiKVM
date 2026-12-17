#!/usr/bin/env bash
# 将本分支发布到个人 GitHub（fork 上游仓库）并向 Reeeabc/MiKVM 提交 PR。
#
# 鉴权（三选一）：
#   1) 环境变量 GITHUB_TOKEN=ghp_xxx（经典 token，勾选 repo 权限）
#   2) 文件 ~/.config/mikvm-github-token 内容为 token
#   3) 已登录的 gh CLI（脚本通过 gh auth token 取用）
#
# 用法：./push_and_pr.sh [个人仓库名，默认 MiKVM-liquidglass]
set -euo pipefail

UPSTREAM="${UPSTREAM:-Reeeabc/MiKVM}"
UPSTREAM_BRANCH="${UPSTREAM_BRANCH:-main}"
BRANCH="${BRANCH:-feature/liquidglass-hotcorner}"
FORK_NAME="${1:-${FORK_NAME:-MiKVM-liquidglass}}"
API="https://api.github.com"
TOKEN_FILE="$HOME/.config/mikvm-github-token"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TMP_DIR="$SCRIPT_DIR/.publish-tmp"
mkdir -p "$TMP_DIR"

log() { printf '\033[36m==>\033[0m %s\n' "$*"; }
die() { printf '\033[31mERROR:\033[0m %s\n' "$*" >&2; exit 1; }

# ---------- 0. token ----------
TOKEN="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
if [[ -z "$TOKEN" && -f "$TOKEN_FILE" ]]; then
  TOKEN="$(tr -d '\r\n' < "$TOKEN_FILE")"
fi
if [[ -z "$TOKEN" ]] && command -v gh >/dev/null 2>&1; then
  TOKEN="$(gh auth token 2>/dev/null || true)"
fi
[[ -n "$TOKEN" ]] || die "缺少 GitHub token。请设置 GITHUB_TOKEN，或写入 $TOKEN_FILE，或先 gh auth login。"

export GIT_TERMINAL_PROMPT=0

# api METHOD PATH [JSON_BODY] [OUT_FILE] -> 输出 HTTP 状态码
api() {
  local method="$1" path="$2" body="${3:-}" out="${4:-}"
  local tmp="$TMP_DIR/resp.json"
  [[ -n "$out" ]] && tmp="$out"
  local code
  local -a args=(-sS -o "$tmp" -w '%{http_code}' -X "$method"
    -H "Authorization: Bearer $TOKEN"
    -H "Accept: application/vnd.github+json"
    -H "X-GitHub-Api-Version: 2022-11-28"
    -H "User-Agent: MiKVM-publish")
  if [[ -n "$body" ]]; then
    args+=(-H "Content-Type: application/json" --data "$body")
  fi
  code=$(curl "${args[@]}" "$API$path")
  if [[ -z "$out" ]]; then
    cat "$tmp"
  else
    printf '%s' "$code"
  fi
}

jpy() { python -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

# ---------- 1. 身份 ----------
log "校验 token 与账号..."
USER_JSON="$(api GET /user)"
if ! printf '%s' "$USER_JSON" | grep -q '"login"'; then
  die "token 无效或无权限：$USER_JSON"
fi
LOGIN="$(printf '%s' "$USER_JSON" | jpy 'd.get("login","")' 2>/dev/null || true)"
[[ -n "$LOGIN" ]] || die "token 无效或无权限：$USER_JSON"
USER_ID="$(printf '%s' "$USER_JSON" | jpy 'd.get("id","")')"
log "账号：$LOGIN (id=$USER_ID)"

# ---------- 2. 确保个人仓库（fork）存在 ----------
log "检查个人仓库 $LOGIN/$FORK_NAME ..."
EXIST_CODE="$(api GET "/repos/$LOGIN/$FORK_NAME" "" /dev/null)"
if [[ "$EXIST_CODE" == "200" ]]; then
  log "已存在 $LOGIN/$FORK_NAME，直接复用。"
else
  log "Fork 上游仓库 $UPSTREAM 到个人空间（名称：$FORK_NAME）..."
  FORK_RESP="$(api POST "/repos/$UPSTREAM/forks" "{\"name\":\"$FORK_NAME\",\"default_branch_only\":true}")"
  log "已发起 fork：$(printf '%s' "$FORK_RESP" | jpy 'd.get("full_name") or d.get("message")' 2>/dev/null || echo "$FORK_RESP")"
  log "等待 GitHub 准备好仓库（最多约 90 秒）..."
  ready=0
  for _ in $(seq 1 45); do
    c="$(api GET "/repos/$LOGIN/$FORK_NAME" "" /dev/null)"
    if [[ "$c" == "200" ]]; then ready=1; break; fi
    sleep 2
  done
  [[ "$ready" == "1" ]] || die "等待 fork 仓库超时，请到 https://github.com/$LOGIN?tab=repositories 确认后重试。"
fi

# ---------- 3. 同步上游并尽量 rebase 到最新基线 ----------
log "获取上游 $UPSTREAM#$UPSTREAM_BRANCH ..."
git fetch "https://github.com/$UPSTREAM.git" "$UPSTREAM_BRANCH:refs/remotes/upstream/$UPSTREAM_BRANCH" --quiet || true
UPSTREAM_SHA="$(git rev-parse "refs/remotes/upstream/$UPSTREAM_BRANCH" 2>/dev/null || true)"
if [[ -n "$UPSTREAM_SHA" ]]; then
  if ! git merge-base --is-ancestor "$UPSTREAM_SHA" HEAD; then
    log "上游有新提交，尝试 rebase 到 $UPSTREAM_SHA ..."
    if ! git -c user.name="$(git config user.name || echo WorkBuddy)" \
                -c user.email="$(git config user.email || echo workbuddy@local)" \
                rebase "$UPSTREAM_SHA"; then
      git rebase --abort 2>/dev/null || true
      log "rebase 有冲突，保留原提交基线（PR 仍可创建，合并时可能需解决冲突）。"
    fi
  fi
fi

# ---------- 4. 提交署名到 GitHub 账号 ----------
NOREPLY="${USER_ID}+${LOGIN}@users.noreply.github.com"
BASE_SHA="$(git merge-base HEAD "refs/remotes/upstream/$UPSTREAM_BRANCH" 2>/dev/null || true)"
if [[ "$(git log -1 --format=%ae)" == "workbuddy@local" && -n "$BASE_SHA" ]]; then
  log "将本分支提交作者重署为 $LOGIN <$NOREPLY> ..."
  git config user.name "$LOGIN"
  git config user.email "$NOREPLY"
  git rebase "$BASE_SHA" --exec 'git commit --amend --no-edit --reset-author' >/dev/null 2>&1 || {
    git rebase --abort 2>/dev/null || true
    log "重署失败，保留原提交作者。"
  }
else
  git config user.name "$LOGIN"
  git config user.email "$NOREPLY"
fi

# ---------- 5. 推送分支到个人仓库 ----------
log "推送分支 $BRANCH -> $LOGIN/$FORK_NAME ..."
git remote remove origin-fork >/dev/null 2>&1 || true
git remote add origin-fork "https://github.com/$LOGIN/$FORK_NAME.git"
# 使用一次性 URL 推送，不把 token 写入 .git/config
git -c credential.helper= push --force \
  "https://x-access-token:${TOKEN}@github.com/${LOGIN}/${FORK_NAME}.git" \
  "HEAD:refs/heads/${BRANCH}"
log "推送完成：https://github.com/$LOGIN/$FORK_NAME/tree/$BRANCH"

# ---------- 6. 创建或复用 PR ----------
TITLE="${PR_TITLE:-feat: seamless liquid-glass hot corner, PC-side hotkeys, TV corner & HDMI switching}"
BODY_FILE="${BODY_FILE:-.github/PR_BODY.md}"
[[ -f "$BODY_FILE" ]] || die "缺少 PR 正文文件：$BODY_FILE"

log "检查是否已有打开的 PR..."
EXIST_PR="$(api GET "/repos/$UPSTREAM/pulls?head=$LOGIN:$BRANCH&state=open")"
PR_URL="$(printf '%s' "$EXIST_PR" | jpy 'd[0]["html_url"] if isinstance(d,list) and d else ""' 2>/dev/null || true)"
if [[ -z "$PR_URL" ]]; then
  log "创建 PR -> $UPSTREAM ($LOGIN:$BRANCH => $UPSTREAM_BRANCH) ..."
  PR_BODY_JSON="$(python - "$TITLE" "$LOGIN:$BRANCH" "$UPSTREAM_BRANCH" "$BODY_FILE" <<'PY'
import json, sys
title, head, base, body_file = sys.argv[1:5]
body = open(body_file, encoding="utf-8").read()
print(json.dumps({"title": title, "head": head, "base": base, "body": body}, ensure_ascii=False))
PY
)"
  RESP_FILE="$TMP_DIR/pr_create.json"
  for attempt in 1 2 3 4 5; do
    code="$(api POST "/repos/$UPSTREAM/pulls" "$PR_BODY_JSON" "$RESP_FILE")"
    if [[ "$code" == "201" ]]; then
      PR_URL="$(jpy 'd["html_url"]' < "$RESP_FILE")"
      break
    fi
    msg="$(jpy 'd.get("errors") or d.get("message")' < "$RESP_FILE" 2>/dev/null || cat "$RESP_FILE")"
    if [[ "$code" == "422" && "$attempt" != "5" ]]; then
      log "PR 创建暂未成功（$msg），10 秒后重试 ($attempt/5)..."
      sleep 10
    else
      cat "$RESP_FILE" >&2
      die "创建 PR 失败（HTTP $code）：$msg"
    fi
  done
fi

log "完成。"
printf '\n个人仓库：https://github.com/%s/%s\n分支：https://github.com/%s/%s/tree/%s\nPR：%s\n' \
  "$LOGIN" "$FORK_NAME" "$LOGIN" "$FORK_NAME" "$BRANCH" "$PR_URL"
