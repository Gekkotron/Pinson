// Rows for the "Connect an AI assistant" card on the Health page: the MCP address and the one-line setup commands.

/** @returns {{label: string, value: string}[]} three rows: Address, Claude Code, Codex */
export function connectInfo(origin) {
  const url = `${origin}/mcp`;
  return [
    { label: 'Address', value: url },
    { label: 'Claude Code', value: `claude mcp add --transport http pinson ${url}` },
    { label: 'Codex', value: `codex mcp add pinson --url ${url}` },
  ];
}
