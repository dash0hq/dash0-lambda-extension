# Welcome to your CDK TypeScript project

This is a blank project for CDK development with TypeScript.

The `cdk.json` file tells the CDK Toolkit how to execute your app.

## Useful commands

* `npm run build`   compile typescript to js
* `npm run watch`   watch for changes and compile
* `npm run test`    perform the jest unit tests
* `npx cdk deploy`  deploy this stack to your default AWS account/region
* `npx cdk diff`    compare deployed stack with current state
* `npx cdk synth`   emits the synthesized CloudFormation template

## Shared databases

`SharedDbStack` holds the PostgreSQL and MySQL instances that `test-db.test.ts` uses, and the VPC, security group and role of the lambdas that connect to them. All PRs share it, and CI does not deploy it. After you change `lib/shared-db-stack.ts`, deploy it to the integration testing account in `eu-central-1`:

```bash
npm run deploy-shared-db
```

The databases accept connections only from the DB lambdas, so you can't connect to them from your machine.
