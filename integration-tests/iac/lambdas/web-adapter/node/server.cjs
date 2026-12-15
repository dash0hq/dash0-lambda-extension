const http = require('http');

http.createServer((req, res) => {
    if (req.url === '/child') {
        res.writeHead(204).end();
        return;
    }
    // The Node instrumentation skips 127.0.0.1 as the OTLP exporter host.
    http.get('http://localhost:8080/child', child => {
        child.resume();
        child.on('end', () => res.writeHead(req.url === '/error' ? 500 : 200).end());
    }).on('error', () => res.writeHead(502).end());
}).listen(8080);
