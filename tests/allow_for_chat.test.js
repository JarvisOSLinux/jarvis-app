'use strict';

// "Allow for this chat" (Project-JARVIS#353) as the browser sends it: the
// browser half of src/transport.js against a stand-in WebSocket.
//   node --test tests/
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'src', 'transport.js'), 'utf8');

function openPage() {
    const sent = [];
    class FakeSocket {
        constructor() {
            this.readyState = 1;
            this.handlers = {};
            FakeSocket.last = this;
        }
        addEventListener(type, fn) { (this.handlers[type] = this.handlers[type] || []).push(fn); }
        send(data) { sent.push(JSON.parse(data)); }
    }
    FakeSocket.OPEN = 1;
    const window = {};
    const context = {
        window,
        WebSocket: FakeSocket,
        location: { protocol: 'http:', host: 'laptop:8318' },
        setTimeout: () => 0,
        setInterval: () => 0,
        clearInterval: () => {},
        console,
    };
    vm.createContext(context);
    vm.runInContext(SOURCE, context);
    window.JarvisTransport.connect();
    return { transport: window.JarvisTransport, sent };
}

test('allowing for the chat approves with for_chat', async () => {
    const { transport, sent } = openPage();
    await transport.invoke('allow_confirmation_for_chat', { id: 'c1' });
    assert.deepEqual(sent, [{ type: 'approve_confirmation', id: 'c1', for_chat: true }]);
});

test('a plain approval does not allow anything later', async () => {
    const { transport, sent } = openPage();
    await transport.invoke('approve_confirmation', { id: 'c2' });
    assert.deepEqual(sent, [{ type: 'approve_confirmation', id: 'c2' }]);
});
