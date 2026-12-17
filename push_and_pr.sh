#!/usr/bin/env bash
# Publish the feature branch to a new GitHub repo and open an upstream PR.
# Requires: GitHub CLI (gh) authenticated, or a GITHUB_TOKEN with repo scope.
set -euo pipefail

UPSTREAM="Reeeabc/MiKVM"
REPO_NAME="${1:-MiKVM-liquidglass}"
BRANCH="feature/liquidglass-hotcorner"
VISIBILITY="${2:-public}"

echo "==> 1. Ensure gh is authenticated"
gh auth status

echo "==> 2. Create a new repository: $(gh api user --jq .login)/${REPO_NAME}"
gh repo create "$REPO_NAME" \
  --"$VISIBILITY" \
  --source=. \
  --remote=origin-fork \
  --push \
  || { echo "Repo may already exist; continuing."; }

echo "==> 3. Push the feature branch"
git push -u origin-fork "$BRANCH"

echo "==> 4. Add upstream remote and fetch"
git remote add upstream "https://github.com/${UPSTREAM}.git" 2>/dev/null || true
git fetch upstream

echo "==> 5. Open PR to upstream"
gh pr create \
  --repo "$UPSTREAM" \
  --head "$(gh api user --jq .login):$BRANCH" \
  --base main \
  --title "feat: seamless liquid-glass hot corner, PC hotkeys, TV corner & HDMI switching" \
  --body-file .github/PR_BODY.md

echo "==> Done."
