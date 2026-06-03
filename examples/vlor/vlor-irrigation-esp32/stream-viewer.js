#!/usr/bin/env node
/**
 * ESP32 Camera Stream Viewer
 *
 * This server acts as a local proxy that:
 * 1. Connects to ESP32 WebSocket at ws://127.0.0.1:3000/ws/video/stream
 * 2. Receives JPEG frames via WebSocket
 * 3. Serves an HTML page with MJPEG streaming
 *
 * Usage:
 *   node stream-viewer.js [port]
 *
 * Default port: 8090 (local server port)
 * ESP32 WebSocket: ws://127.0.0.1:3000/ws/video/stream
 */

const http = require('http');
const fs = require('fs');
const path = require('path');
const WebSocket = require('ws');

const PORT = parseInt(process.argv[2]) || 8090;
const ESP32_WS_URL = process.env.ESP32_WS_URL || 'ws://127.0.0.1:3000/ws/stream/app';
const WS_AUTH_TOKEN = process.env.WS_AUTH_TOKEN || 'eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJ1c2VyX2lkIjoxMywiZXhwIjoxNzc3MzQyMDc5fQ.K2Ivu6jaL0cojg19jlGQeSuXX5ZCnptLy_q5n5zbQUw';

// Latest completed frame
let latestFrame = null;
let frameTimestamp = null;
let frameCounter = 0;

// MJPEG stream clients
const mjpegClients = [];

// WebSocket connection to ESP32
let esp32Ws = null;
let wsConnected = false;
let reconnectAttempts = 0;
const MAX_RECONNECT_DELAY = 30000; // 30 seconds
const RECONNECT_BASE_DELAY = 1000; // 1 second

// Subscription state
let isSubscribed = false;
let subscribeTimer = null;
const SUBSCRIBE_DEVICE_ID = 'esp32s3_0ff0a8';

function sendSubscribeMessage() {
  if (!esp32Ws || esp32Ws.readyState !== WebSocket.OPEN) {
    console.log('[Subscribe] WebSocket not ready, will retry...');
    return;
  }

  const msg = JSON.stringify({
    action: 'subscribe',
    device_id: SUBSCRIBE_DEVICE_ID
  });

  console.log(`[Subscribe] Sending: ${msg}`);
  esp32Ws.send(msg);
}

function handleSubscribeResponse(data) {
  try {
    const text = data.toString('utf8');
    const parsed = JSON.parse(text);

    if (parsed.type === 'subscribed' && parsed.device_id === SUBSCRIBE_DEVICE_ID) {
      console.log(`[Subscribe] Successfully subscribed to ${SUBSCRIBE_DEVICE_ID}`);
      isSubscribed = true;
      if (subscribeTimer) {
        clearTimeout(subscribeTimer);
        subscribeTimer = null;
      }
      return true;
    }
  } catch (e) {
    // Not a JSON message, ignore
  }
  return false;
}

function scheduleSubscribe() {
  if (isSubscribed) return;

  subscribeTimer = setTimeout(() => {
    if (!isSubscribed) {
      console.log('[Subscribe] Not yet subscribed, retrying in 60s...');
      sendSubscribeMessage();
      scheduleSubscribe();
    }
  }, 60000); // 1 minute
}

function terminateConnection() {
  if (esp32Ws) {
    // Remove all listeners to prevent reconnection logic from firing
    esp32Ws.removeAllListeners();
    
    if (esp32Ws.readyState === WebSocket.OPEN || esp32Ws.readyState === WebSocket.CONNECTING) {
      // Send proper close frame
      esp32Ws.close(1000, 'Client shutting down');
    }
    
    // Force terminate after timeout if close doesn't complete
    setTimeout(() => {
      if (esp32Ws) {
        esp32Ws.terminate();
      }
    }, 2000);
    
    esp32Ws = null;
  }
}

function connectToEsp32() {
  if (wsConnected) return;

  // Clean up existing connection first
  if (esp32Ws) {
    terminateConnection();
  }

  console.log(`[WebSocket] Connecting to ESP32: ${ESP32_WS_URL}`);
  
  // Build WebSocket options with Authorization header if token is set
  const wsOptions = {
    handshakeTimeout: 10000,
  };
  if (WS_AUTH_TOKEN) {
    wsOptions.headers = {
      "Authorization": `Bearer ${WS_AUTH_TOKEN}`
    };
    console.log('[WebSocket] Using Bearer token authentication');
  }
  
  esp32Ws = new WebSocket(ESP32_WS_URL, wsOptions);

  esp32Ws.on('open', () => {
    console.log('[WebSocket] Connected to ESP32');
    wsConnected = true;
    reconnectAttempts = 0;
    logStatus('Connected to ESP32');

    // Send subscribe message immediately
    sendSubscribeMessage();
    scheduleSubscribe();
  });

  esp32Ws.on('message', (data) => {
    // Handle subscribe response
    if (!isSubscribed && handleSubscribeResponse(data)) {
      return;
    }

    // Data can be Buffer or string
    const frameData = Buffer.isBuffer(data) ? data : Buffer.from(data);
    
    if (frameData.length === 0) return;
    
    // Check if it's a valid JPEG (starts with FF D8)
    if (frameData[0] !== 0xFF || frameData[1] !== 0xD8) {
      // Might be a text message or invalid frame
      try {
        const text = frameData.toString('utf8');
        console.log(`[WebSocket] Received text message: ${text.substring(0, 100)}`);
      } catch (e) {
        // Ignore invalid data
      }
      return;
    }

    frameCounter++;
    frameTimestamp = new Date();
    latestFrame = frameData;

    console.log(`[WebSocket] Frame #${frameCounter}: ${frameData.length} bytes`);
    logStatus(`Receiving frames (${frameCounter} frames)`);
  });

  esp32Ws.on('error', (error) => {
    console.error(`[WebSocket] Error: ${error.message}`);
    wsConnected = false;
    logStatus(`Connection error: ${error.message}`);
  });

  esp32Ws.on('close', (code, reason) => {
    console.log(`[WebSocket] Disconnected (code: ${code}, reason: ${reason || 'none'})`);
    wsConnected = false;
    isSubscribed = false;
    if (subscribeTimer) {
      clearTimeout(subscribeTimer);
      subscribeTimer = null;
    }
    logStatus('Disconnected, will reconnect...');
    
    // Clean up the connection
    if (esp32Ws) {
      esp32Ws.removeAllListeners();
      esp32Ws = null;
    }

    // Attempt to reconnect
    scheduleReconnect();
  });
}

function scheduleReconnect() {
  if (wsConnected) return;
  
  reconnectAttempts++;
  const delay = Math.min(
    RECONNECT_BASE_DELAY * Math.pow(2, reconnectAttempts - 1),
    MAX_RECONNECT_DELAY
  );
  
  console.log(`[WebSocket] Reconnecting in ${delay}ms (attempt ${reconnectAttempts})`);
  
  setTimeout(() => {
    connectToEsp32();
  }, delay);
}

function logStatus(message) {
  // Update status for HTTP endpoint
  lastStatusMessage = message;
}

let lastStatusMessage = 'Initializing...';

// HTTP Server
const server = http.createServer((req, res) => {
  const url = new URL(req.url, `http://${req.headers.host}`);

  // CORS headers
  res.setHeader('Access-Control-Allow-Origin', '*');
  res.setHeader('Access-Control-Allow-Methods', 'GET, POST, OPTIONS');
  res.setHeader('Access-Control-Allow-Headers', 'Content-Type');

  if (req.method === 'OPTIONS') {
    res.writeHead(204);
    res.end();
    return;
  }

  // Serve the HTML viewer
  if (url.pathname === '/' || url.pathname === '/index.html') {
    const htmlPath = path.join(__dirname, 'stream-viewer.html');
    fs.readFile(htmlPath, (err, data) => {
      if (err) {
        res.writeHead(500);
        res.end('Error loading viewer');
        return;
      }
      res.writeHead(200, { 'Content-Type': 'text/html' });
      res.end(data);
    });
    return;
  }

  // MJPEG stream endpoint
  if (url.pathname === '/stream.mjpeg') {
    res.writeHead(200, {
      'Content-Type': 'multipart/x-mixed-replace; boundary=frameboundary',
      'Cache-Control': 'no-cache',
      'Connection': 'keep-alive',
      'Pragma': 'no-cache'
    });

    const clientId = Date.now();
    mjpegClients.push({ id: clientId, res });
    console.log(`[Stream] Client ${clientId} connected (${mjpegClients.length} total)`);

    // Send current frame immediately
    if (latestFrame) {
      sendMjpegFrame(res, latestFrame);
    }

    req.on('close', () => {
      const index = mjpegClients.findIndex(c => c.id === clientId);
      if (index !== -1) {
        mjpegClients.splice(index, 1);
      }
      console.log(`[Stream] Client ${clientId} disconnected (${mjpegClients.length} total)`);
    });
    return;
  }

  // Status endpoint
  if (url.pathname === '/status' && req.method === 'GET') {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({
      frames_received: frameCounter,
      last_frame_at: frameTimestamp,
      has_frame: latestFrame !== null,
      frame_size: latestFrame ? latestFrame.length : 0,
      viewers: mjpegClients.length,
      ws_connected: wsConnected,
      ws_url: ESP32_WS_URL,
      status: lastStatusMessage
    }));
    return;
  }

  // 404
  res.writeHead(404);
  res.end('Not found');
});

function sendMjpegFrame(res, frameData) {
  const boundary = '\r\n--frameboundary\r\n';
  const header = `Content-Type: image/jpeg\r\nContent-Length: ${frameData.length}\r\n\r\n`;

  try {
    res.write(boundary + header);
    res.write(frameData);
  } catch (e) {
    console.error('[Stream] Error sending frame:', e.message);
  }
}

// Broadcast new frames to all MJPEG clients
setInterval(() => {
  if (latestFrame && mjpegClients.length > 0) {
    const clientsToRemove = [];

    for (const client of mjpegClients) {
      try {
        sendMjpegFrame(client.res, latestFrame);
      } catch (e) {
        clientsToRemove.push(client.id);
      }
    }

    // Remove dead clients
    if (clientsToRemove.length > 0) {
      for (let i = mjpegClients.length - 1; i >= 0; i--) {
        if (clientsToRemove.includes(mjpegClients[i].id)) {
          mjpegClients.splice(i, 1);
        }
      }
    }
  }
}, 100);

// Start WebSocket connection to ESP32
connectToEsp32();

// Graceful shutdown
function shutdown() {
  console.log('\n[Shutdown] Closing connections...');
  
  if (subscribeTimer) {
    clearTimeout(subscribeTimer);
  }
  
  terminateConnection();
  
  server.close(() => {
    console.log('[Shutdown] HTTP server closed');
    process.exit(0);
  });
  
  // Force exit after 3 seconds
  setTimeout(() => {
    process.exit(0);
  }, 3000);
}

process.on('SIGINT', shutdown);
process.on('SIGTERM', shutdown);

if (process.platform === 'win32') {
  process.on('SIGBREAK', shutdown);
}

server.listen(PORT, '0.0.0.0', () => {
  console.log(`
========================================
  ESP32 Camera Stream Viewer (WebSocket)
========================================

  Viewer:  http://localhost:${PORT}/
  Stream:  http://localhost:${PORT}/stream.mjpeg
  Status:  http://localhost:${PORT}/status

  WebSocket Source:
    ${ESP32_WS_URL}
    Connected: ${wsConnected ? 'Yes' : 'No'}
    Auth: ${WS_AUTH_TOKEN ? 'Enabled (Bearer token)' : 'Disabled'}

  To change WebSocket URL:
    export ESP32_WS_URL=ws://YOUR_ESP32_IP:3000/ws/stream/device?device_id=xxx

  To enable Authentication:
    export WS_AUTH_TOKEN=your_token_here

  Waiting for frames...
========================================
  `);
});
