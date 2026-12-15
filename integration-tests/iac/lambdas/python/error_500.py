import json

MESSAGES = {
    404: 'Not Found',
    500: 'Internal Server Error',
}


def handler(event, context):
    # The tests pick the status code through the query string; without one,
    # the function returns a 500.
    params = (event.get('queryStringParameters') if isinstance(event, dict) else None) or {}
    status_code = int(params.get('status', 500))
    return {
        'statusCode': status_code,
        'body': json.dumps({
            'error': MESSAGES.get(status_code, 'Error'),
        }),
    }
