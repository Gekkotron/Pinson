// Run with: node --test tests/web/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { connectInfo } from '../../web/js/mcp-connect.js';

test('connect rows for a LAN address', () => {
  assert.deepEqual(connectInfo('http://192.168.1.100:8082'), [
    { label: 'Address', value: 'http://192.168.1.100:8082/mcp' },
    { label: 'Claude Code', value: 'claude mcp add --transport http pinson http://192.168.1.100:8082/mcp' },
    { label: 'Codex', value: 'codex mcp add pinson --url http://192.168.1.100:8082/mcp' },
  ]);
});

test('address follows the origin', () => {
  assert.equal(connectInfo('http://pinson.local')[0].value, 'http://pinson.local/mcp');
});
