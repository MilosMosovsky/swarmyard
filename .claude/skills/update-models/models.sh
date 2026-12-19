#!/bin/sh
# What the model-update skill decides from. Prints; changes nothing.
#   models.sh cli      models and efforts the installed CLIs offer on this account
#   models.sh scores   OpenAI, Google and Anthropic models at each effort, by
#                      Artificial Analysis (https://artificialanalysis.ai/)
set -eu

api="${AA_API:-https://artificialanalysis.ai/api/v2/language/models/free}"
# In the main checkout, so that every worktree finds it. Git ignores the file.
env_file="${AA_ENV_FILE:-$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/.env}"

cli() {
  echo "# antigravity (Gemini only)"
  agy models | awk '$1 ~ /^gemini-/ && $1 !~ /orchestrator/ { print $1 }' | sort
  echo "# codex"
  jq -r '.models[] | select(.visibility == "list")
    | "\(.slug)\t\([.supported_reasoning_levels[].effort] | join(","))"' \
    "${CODEX_HOME:-$HOME/.codex}/models_cache.json"
  echo "# claude: haiku, sonnet, opus and fable always mean the newest one"
  claude --version
}

scores() {
  key="${AI_KEY:-}"
  [ -n "$key" ] || [ ! -r "$env_file" ] ||
    key="$(sed -n 's/^AI_KEY=//p' "$env_file" | tr -d "\"'" | tail -1)"
  [ -n "$key" ] || {
    echo "No key. Make a free one at https://artificialanalysis.ai/ and save it as AI_KEY=... in $env_file" >&2
    exit 3
  }
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  page=1
  while :; do
    # The key goes in by stdin, so that it is in no process list.
    printf 'header = "x-api-key: %s"\n' "$key" |
      curl -fsS --max-time 30 --config - -o "$dir/$page.json" "$api?page=$page"
    [ "$(jq .pagination.has_more "$dir/$page.json")" = true ] || break
    page=$((page + 1))
    [ "$page" -le 20 ] || { echo "More than 20 pages: the API changed." >&2; exit 1; }
  done
  jq -rs '
    "# Artificial Analysis Intelligence Index v\(.[0].intelligence_index_version)",
    "company\tmodel\treleased\tindex\t$/task\ttokens/s\t$in/$out",
    ([.[].data[]
      | select(.model_creator.name | IN("OpenAI", "Google", "Anthropic"))
      | select(.evaluations.artificial_analysis_intelligence_index != null)]
     | sort_by(.model_creator.name, -.evaluations.artificial_analysis_intelligence_index)[]
     | [.model_creator.name, .name, (.release_date // "?"),
        (.evaluations.artificial_analysis_intelligence_index * 10 | round / 10),
        (.artificial_analysis_intelligence_index_cost.cost_per_task
          | if type == "object" then .total_cost else . end // "?"),
        (.performance_v3.mean_output_tokens_per_second // "?" | if type == "number" then round else . end),
        "\(.pricing.price_1m_input_tokens)/\(.pricing.price_1m_output_tokens)"]
     | @tsv)' "$dir"/*.json
}

case "${1:-}" in
  cli) cli ;;
  scores) scores ;;
  *) sed -n '2,6p' "$0" >&2; exit 2 ;;
esac
