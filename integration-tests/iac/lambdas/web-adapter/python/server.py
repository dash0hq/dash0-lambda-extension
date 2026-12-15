import requests
from flask import Flask, request

app = Flask(__name__)


@app.get('/child')
def child():
    return '', 204


@app.get('/ok')
@app.get('/error')
def handle():
    requests.get('http://127.0.0.1:8080/child', timeout=3).raise_for_status()
    return '', 500 if request.path == '/error' else 200


app.run(port=8080, threaded=True)
