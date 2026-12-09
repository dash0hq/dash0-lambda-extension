import json
import time
import requests

def handler(event, context):
    payload = {
      "title": 'foo',
      "current_lambda": context.function_name,
      "body": 'bar',
      "userId": 1,
    }
    response = requests.post("https://jsonplaceholder.typicode.com/posts", json=payload)

    print(f"response.status_code: {response.status_code}")

    # Gives the extension time to receive the logs and metrics before the invocation ends.
    time.sleep(1)

    print(event['non_existent_key'])  # This will raise a KeyError
    
    return {
        'statusCode': 200,
        'body': json.dumps('Hello from Lambda!')
    }
