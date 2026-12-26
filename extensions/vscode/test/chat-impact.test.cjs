const assert = require('node:assert/strict');
const { once } = require('node:events');
const { readFileSync } = require('node:fs');
const { createServer } = require('node:http');
const { test } = require('node:test');
const vm = require('node:vm');
const { NestWeaverApi } = require('../out/api');

function registerChat(api) {
  let handle;
  const vscode = {
    chat: {
      createChatParticipant(_id, callback) {
        handle = callback;
        return {};
      },
    },
    Uri: { joinPath() {} },
  };
  const exports = {};
  const filename = require.resolve('../out/chatParticipant');
  vm.runInNewContext(readFileSync(filename, 'utf8'), {
    exports,
    require: (id) => id === 'vscode' ? vscode : require(id),
  }, { filename });
  exports.registerChatParticipant({ subscriptions: [] }, api);
  return async (prompt) => {
    const output = [];
    await handle({ prompt }, {}, { markdown: (text) => output.push(text) });
    return output.join('');
  };
}

async function fixture(t, routes) {
  const requests = [];
  const server = createServer((request, response) => {
    requests.push(request.url);
    const [status, body] = routes[request.url] ?? [404, { error: 'Not found' }];
    response.writeHead(status, { 'Content-Type': 'application/json' });
    response.end(JSON.stringify(body));
  });
  t.after(() => new Promise((resolve) => server.close(resolve)));
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const api = new NestWeaverApi(`http://127.0.0.1:${server.address().port}`);
  return { chat: registerChat(api), requests };
}

test('impact chat resolves exact-case, qualified names and encodes the returned UID', async (t) => {
  const spec = 'src/architecture & b.ts::BuildGuide';
  const uid = 'sym:repo:/part#one';
  const symbolPath = `/api/v1/symbol/${encodeURIComponent(spec)}`;
  const impactPath = `/api/v1/impact/${encodeURIComponent(uid)}`;
  const { chat, requests } = await fixture(t, {
    [symbolPath]: [200, { symbol: { uid, name: 'BuildGuide' } }],
    [impactPath]: [200, { nodes: [
      { uid, name: 'BuildGuide', file_path: 'src/architecture & b.ts', start_line: 2, role: 'target' },
      { uid: 'caller-uid', name: 'ExistingCaller', file_path: 'src/caller.ts', start_line: 6, role: 'caller' },
    ] }],
  });
  const output = await chat(`What is the impact of \`${spec}\`?`);
  const callers = await chat(`callers of "${spec}"`);
  assert.deepEqual(requests, [symbolPath, impactPath, symbolPath, impactPath]);
  assert.match(output, /Impact of src\/architecture & b\.ts::BuildGuide.*\(1 affected symbol\)/);
  assert.match(output, /ExistingCaller.*src\/caller\.ts:6/);
  assert.doesNotMatch(output, /- `BuildGuide`/);
  assert.match(callers, /ExistingCaller.*src\/caller\.ts:6/);
});

test('impact syntax preserves guide-like names and quoted literals and excludes a lone target', async (t) => {
  const { chat, requests } = await fixture(t, {
    '/api/v1/symbol/BuildGuide': [200, { symbol: { uid: 'build-uid' } }],
    '/api/v1/symbol/BuildGuide()': [200, { symbol: { uid: 'literal-uid' } }],
    '/api/v1/impact/build-uid': [200, { nodes: [{ uid: 'build-uid', name: 'BuildGuide', role: 'target' }] }],
    '/api/v1/impact/literal-uid': [200, { nodes: [{ uid: 'literal-uid', name: 'BuildGuide()', role: 'target' }] }],
    '/api/v1/guide': [200, { content: 'Existing architecture guide' }],
  });
  const impact = await chat('what calls BuildGuide()?');
  assert.match(impact, /Impact of BuildGuide.*0 affected symbols/);
  assert.doesNotMatch(impact, /- `BuildGuide`/);
  assert.match(await chat('impact of BuildGuide'), /Impact of BuildGuide.*0 affected symbols/);
  assert.match(await chat('impact of `BuildGuide()`'), /Impact of BuildGuide\(\).*0 affected symbols/);
  assert.match(await chat('show me the architecture guide'), /Existing architecture guide/);
  assert.deepEqual(requests, [
    '/api/v1/symbol/BuildGuide', '/api/v1/impact/build-uid',
    '/api/v1/symbol/BuildGuide', '/api/v1/impact/build-uid',
    '/api/v1/symbol/BuildGuide()', '/api/v1/impact/literal-uid', '/api/v1/guide',
  ]);
});

test('missing and ambiguous symbols have guidance and skip the impact request', async (t) => {
  const { chat, requests } = await fixture(t, {
    '/api/v1/symbol/MissingName': [404, { error: 'Symbol not found' }],
    '/api/v1/symbol/AmbiguousName': [409, { error: 'ambiguous', candidates: [{}, {}] }],
  });
  assert.match(await chat('impact MissingName'), /Check its spelling and case/);
  assert.match(await chat('blast radius of AmbiguousName'), /Use a file::name or symbol UID/);
  assert.deepEqual(requests, ['/api/v1/symbol/MissingName', '/api/v1/symbol/AmbiguousName']);
});

test('impact HTTP errors and malformed successes never report zero impact', async (t) => {
  const { chat } = await fixture(t, {
    '/api/v1/symbol/Busy': [200, { symbol: { uid: 'busy-uid' } }],
    '/api/v1/impact/busy-uid': [503, { message: 'Publication in progress' }],
    '/api/v1/symbol/Invalid': [200, { symbol: { uid: 'invalid-uid' } }],
    '/api/v1/impact/invalid-uid': [200, { error: 'Unexpected envelope' }],
  });
  const failed = await chat('impact Busy');
  const invalid = await chat('what calls Invalid?');
  assert.match(failed, /Error: HTTP 503: Publication in progress/);
  assert.match(invalid, /Error: The impact endpoint did not return affected symbols/);
  assert.doesNotMatch(failed + invalid, /0 affected symbols/);
});

test('explicit chat search displays results even when the query contains an impact keyword', async (t) => {
  const path = '/api/v1/search?q=impact%20%26%20ExactName&limit=10';
  const { chat, requests } = await fixture(t, {
    [path]: [200, [{ name: 'ExactName', kind: 'function', file_path: 'main.js', start_line: 2 }]],
  });
  assert.match(await chat('search impact & ExactName'), /ExactName.*main\.js:2/);
  assert.match(await chat('  find impact & ExactName'), /ExactName.*main\.js:2/);
  assert.deepEqual(requests, [path, path]);
});

test('ordinary search still displays the server search result', async (t) => {
  const path = '/api/v1/search?q=ExactName&limit=10';
  const { chat, requests } = await fixture(t, {
    [path]: [200, [{ name: 'ExactName', kind: 'function', file_path: 'main.js', start_line: 2 }]],
  });
  assert.match(await chat('search ExactName'), /ExactName.*main\.js:2/);
  assert.deepEqual(requests, [path]);
});
