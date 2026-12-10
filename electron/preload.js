'use strict';

const { contextBridge, ipcRenderer } = require('electron');

// Map of eventName -> Set of wrapper listeners so unlisten() works identically to Tauri v2
const listenerRegistry = new Map();

function addEventListener(eventName, callback) {
  let set = listenerRegistry.get(eventName);
  if (!set) {
    set = new Set();
    listenerRegistry.set(eventName, set);
  }
  set.add(callback);
  return () => {
    const s = listenerRegistry.get(eventName);
    if (s) {
      s.delete(callback);
      if (s.size === 0) listenerRegistry.delete(eventName);
    }
  };
}

ipcRenderer.on('xtra:event', (_ipcEvent, msg) => {
  if (!msg || typeof msg.event !== 'string') return;
  const set = listenerRegistry.get(msg.event);
  if (!set || set.size === 0) return;
  const tauriLikeEvent = { event: msg.event, payload: msg.payload };
  for (const cb of Array.from(set)) {
    try {
      cb(tauriLikeEvent);
    } catch (err) {
      console.error('[xtra-preload] listener error for', msg.event, err);
    }
  }
});

// Drop-in Tauri v2 compatibility layer so ui/app.js and ui/pip.html run unmodified!
contextBridge.exposeInMainWorld('__TAURI__', {
  core: {
    invoke: (cmd, args = {}) => ipcRenderer.invoke('xtra:invoke', cmd, args),
  },
  event: {
    listen: async (eventName, callback) => {
      return addEventListener(eventName, callback);
    },
  },
});

// Optional metadata hook for Electron-specific UI badges / diagnostics
contextBridge.exposeInMainWorld('__XTRA_RUNTIME__', {
  engine: 'electron',
  electron: process.versions.electron || '',
  chrome: process.versions.chrome || '',
  node: process.versions.node || '',
});
