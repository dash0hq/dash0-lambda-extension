import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as rds from 'aws-cdk-lib/aws-rds';

// CloudFormation exports that every PR's DbTestingStack imports to join the shared VPC.
export const SHARED_DB_EXPORTS = {
  vpcId: 'shared-db-vpc-id',
  lambdaSubnetIds: ['shared-db-lambda-subnet-1-id', 'shared-db-lambda-subnet-2-id'],
  lambdaSecurityGroupId: 'shared-db-lambda-security-group-id',
  lambdaRoleArn: 'shared-db-lambda-role-arn',
};

export class SharedDbStack extends cdk.Stack {
  constructor(scope: Construct, id: string, props?: cdk.StackProps) {
    super(scope, id, props);

    const vpc = new ec2.Vpc(this, 'SharedDbVpc', {
      vpcName: 'shared-db-vpc',
      maxAzs: 2,
      natGateways: 0,
    });

    // The DB lambdas export telemetry to the public Dash0 ingress. It is reachable over IPv6, so an
    // egress-only gateway replaces a NAT gateway and its hourly charge. Only the lambda subnets get
    // IPv6; the public subnets that hold the databases stay IPv4-only.
    const ipv6Cidr = new ec2.CfnVPCCidrBlock(this, 'Ipv6Cidr', {
      vpcId: vpc.vpcId,
      amazonProvidedIpv6CidrBlock: true,
    });
    const egressOnlyGateway = new ec2.CfnEgressOnlyInternetGateway(this, 'EgressOnlyGateway', {
      vpcId: vpc.vpcId,
    });
    const subnetIpv6Cidrs = cdk.Fn.cidr(
      cdk.Fn.select(0, vpc.vpcIpv6CidrBlocks),
      vpc.isolatedSubnets.length,
      '64',
    );
    vpc.isolatedSubnets.forEach((subnet, i) => {
      const cfnSubnet = subnet.node.defaultChild as ec2.CfnSubnet;
      cfnSubnet.ipv6CidrBlock = cdk.Fn.select(i, subnetIpv6Cidrs);
      cfnSubnet.addDependency(ipv6Cidr);
      (subnet as ec2.PrivateSubnet).addIpv6DefaultEgressOnlyInternetRoute(egressOnlyGateway.ref);
    });

    const rdsSg = new ec2.SecurityGroup(this, 'RdsSg', {
      vpc,
      description: 'Security group for shared RDS instances',
    });
    rdsSg.addIngressRule(ec2.Peer.anyIpv4(), ec2.Port.tcp(5432), 'Allow public PostgreSQL access');
    rdsSg.addIngressRule(ec2.Peer.anyIpv4(), ec2.Port.tcp(3306), 'Allow public MySQL access');

    const lambdaSg = new ec2.SecurityGroup(this, 'DbLambdaSg', {
      vpc,
      description: 'Security group for the lambdas that use the shared RDS instances',
      allowAllIpv6Outbound: true,
    });
    rdsSg.addIngressRule(lambdaSg, ec2.Port.tcp(5432), 'Allow PostgreSQL access from the DB lambdas');
    rdsSg.addIngressRule(lambdaSg, ec2.Port.tcp(3306), 'Allow MySQL access from the DB lambdas');

    // Lambda deletes a function's network interfaces with its execution role, after the function is
    // gone. A role in the PR stack would be deleted first and leave them orphaned.
    const lambdaRole = new iam.Role(this, 'DbLambdaRole', {
      assumedBy: new iam.ServicePrincipal('lambda.amazonaws.com'),
      managedPolicies: [
        iam.ManagedPolicy.fromAwsManagedPolicyName('service-role/AWSLambdaVPCAccessExecutionRole'),
      ],
    });

    const postgresInstance = new rds.DatabaseInstance(this, 'PostgresInstance', {
      instanceIdentifier: 'shared-db-testing-postgres',
      engine: rds.DatabaseInstanceEngine.postgres({
        version: rds.PostgresEngineVersion.VER_16,
      }),
      instanceType: ec2.InstanceType.of(ec2.InstanceClass.T3, ec2.InstanceSize.MICRO),
      vpc,
      vpcSubnets: { subnetType: ec2.SubnetType.PUBLIC },
      publiclyAccessible: true,
      securityGroups: [rdsSg],
      databaseName: 'testdb',
      credentials: rds.Credentials.fromGeneratedSecret('postgres'),
      removalPolicy: cdk.RemovalPolicy.DESTROY,
      deletionProtection: false,
    });

    const mysqlInstance = new rds.DatabaseInstance(this, 'MysqlInstance', {
      instanceIdentifier: 'shared-db-testing-mysql',
      engine: rds.DatabaseInstanceEngine.mysql({
        version: rds.MysqlEngineVersion.VER_8_0,
      }),
      instanceType: ec2.InstanceType.of(ec2.InstanceClass.T3, ec2.InstanceSize.MICRO),
      vpc,
      vpcSubnets: { subnetType: ec2.SubnetType.PUBLIC },
      publiclyAccessible: true,
      securityGroups: [rdsSg],
      databaseName: 'testdb',
      credentials: rds.Credentials.fromGeneratedSecret('admin'),
      removalPolicy: cdk.RemovalPolicy.DESTROY,
      deletionProtection: false,
    });

    new cdk.CfnOutput(this, 'VpcId', {
      value: vpc.vpcId,
      exportName: SHARED_DB_EXPORTS.vpcId,
    });
    SHARED_DB_EXPORTS.lambdaSubnetIds.forEach((exportName, i) => {
      new cdk.CfnOutput(this, `LambdaSubnet${i + 1}Id`, {
        value: vpc.isolatedSubnets[i].subnetId,
        exportName,
      });
    });
    new cdk.CfnOutput(this, 'LambdaSecurityGroupId', {
      value: lambdaSg.securityGroupId,
      exportName: SHARED_DB_EXPORTS.lambdaSecurityGroupId,
    });
    new cdk.CfnOutput(this, 'LambdaRoleArn', {
      value: lambdaRole.roleArn,
      exportName: SHARED_DB_EXPORTS.lambdaRoleArn,
    });

    new cdk.CfnOutput(this, 'PostgresHost', {
      value: postgresInstance.dbInstanceEndpointAddress,
    });
    new cdk.CfnOutput(this, 'PostgresPort', {
      value: postgresInstance.dbInstanceEndpointPort,
    });
    new cdk.CfnOutput(this, 'PostgresSecretArn', {
      value: postgresInstance.secret!.secretArn,
    });

    new cdk.CfnOutput(this, 'MysqlHost', {
      value: mysqlInstance.dbInstanceEndpointAddress,
    });
    new cdk.CfnOutput(this, 'MysqlPort', {
      value: mysqlInstance.dbInstanceEndpointPort,
    });
    new cdk.CfnOutput(this, 'MysqlSecretArn', {
      value: mysqlInstance.secret!.secretArn,
    });
  }
}
