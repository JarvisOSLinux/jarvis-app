'use strict';

// The browser half of src/transport.js, run by node against a stand-in
// WebSocket: which closes the page connects again after, and which end it.
//   node --test tests/
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'src', 'transport.js'), 'utf8');

function page() {
    const sockets = [];
    const timers = [];
    class FakeSocket {
        constructor(url) {
            this.url = url;
            this.readyState = 0;
            this.handlers = {};
            sockets.push(this);
        }
        addEventListener(type, fn) { (this.handlers[type] = this.handlers[type] || []).push(fn); }
        fire(type, event) { for (const fn of this.handlers[type] || []) fn(event || {}); }
        send() {}
    }
    FakeSocket.OPEN = 1;
    const window = {};
    const context = {
        window,
        WebSocket: FakeSocket,
        location: { protocol: 'http:', host: 'laptop:8318' },
        setTimeout: (fn, ms) => { timers.push({ fn, ms }); return timers.length; },
        setInterval: () => 0,
        clearInterval: () => {},
        console,
    };
    vm.createContext(context);
    vm.runInContext(SOURCE, context);
    const transport = window.JarvisTransport;
    transport.connect();
    return {
        transport,
        sockets,
        closeWith(code, reason = '') {
            sockets[sockets.length - 1].fire('close', { code, reason });
        },
        runTimers() {
            const due = timers.splice(0);
            for (const t of due) t.fn();
            return due;
        },
    };
}

test('the page opens the gateway socket', () => {
    const p = page();
    assert.equal(p.sockets.length, 1);
    assert.equal(p.sockets[0].url, 'ws://laptop:8318/ws');
});

test('JARVIS away (4010) is tried again, as a restart needs', () => {
    const p = page();
    p.closeWith(4010, 'JARVIS is not running on the host');
    assert.equal(p.runTimers().length, 1);
    assert.equal(p.sockets.length, 2);
    assert.equal(p.transport.endsSession(4010), false);
});

test('a dropped connection is tried again', () => {
    const p = page();
    p.closeWith(1006);
    p.runTimers();
    assert.equal(p.sockets.length, 2);
});

test('the gateway ending the session on purpose is not tried again', () => {
    for (const code of [4003, 4008, 4009]) {
        const p = page();
        p.closeWith(code, 'ended');
        assert.equal(p.runTimers().length, 0, String(code));
        assert.equal(p.sockets.length, 1, String(code));
        assert.equal(p.transport.endsSession(code), true, String(code));
    }
});

test('the wait grows while JARVIS stays away, up to 15 s', () => {
    const p = page();
    const waits = [];
    for (let i = 0; i < 6; i++) {
        p.closeWith(4010);
        const due = p.runTimers();
        waits.push(due[0].ms);
    }
    assert.deepEqual(waits, [1000, 2000, 4000, 8000, 15000, 15000]);
});
