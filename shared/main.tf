terraform {
  # 1.11 is the floor for lambda-utils, which uses write-only arguments.
  required_version = ">= 1.11"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.37"
    }
  }

  backend "s3" {
    bucket       = "jluszcz-tf-state"
    key          = "list-of-lists/shared"
    region       = "us-east-2"
    use_lockfile = true
  }
}

variable "aws_region" {
  type    = string
  default = "us-east-2"
}

provider "aws" {
  region = var.aws_region
}

data "aws_caller_identity" "current" {}

data "aws_iam_openid_connect_provider" "github" {
  url = "https://token.actions.githubusercontent.com"
}

# Generator bucket

resource "aws_s3_bucket" "generator" {
  bucket           = format("list-of-lists-%s-%s-an", data.aws_caller_identity.current.account_id, var.aws_region)
  bucket_namespace = "account-regional"
}

resource "aws_s3_bucket_public_access_block" "generator" {
  bucket = aws_s3_bucket.generator.id

  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_versioning" "generator" {
  bucket = aws_s3_bucket.generator.id
  versioning_configuration {
    status = "Enabled"
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "generator" {
  depends_on = [aws_s3_bucket_versioning.generator]

  bucket = aws_s3_bucket.generator.id

  rule {
    id = "expire-noncurrent"

    noncurrent_version_expiration {
      noncurrent_days = 30
    }

    status = "Enabled"
  }

  rule {
    id     = "abort-mpu"
    status = "Enabled"

    abort_incomplete_multipart_upload {
      days_after_initiation = 7
    }
  }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "generator" {
  bucket = aws_s3_bucket.generator.id

  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "aws:kms"
    }
    bucket_key_enabled = true
  }
}

# Lambda

data "aws_iam_policy_document" "s3" {
  statement {
    actions = ["s3:PutObject"]
    # Intentionally broad: grants write access to index.html in any bucket in the account
    # to support deploying to multiple site buckets without updating this policy per site.
    resources = ["arn:aws:s3:::*/index.html"]
  }

  statement {
    actions   = ["s3:GetObject"]
    resources = ["${aws_s3_bucket.generator.arn}/*"]
  }

  statement {
    actions   = ["s3:ListBucket"]
    resources = ["${aws_s3_bucket.generator.arn}"]
  }
}

resource "aws_iam_policy" "s3" {
  name   = "list-of-lists.s3"
  policy = data.aws_iam_policy_document.s3.json
}

resource "aws_iam_role_policy_attachment" "s3" {
  role       = module.lambda.role_name
  policy_arn = aws_iam_policy.s3.arn
}

# CreateInvalidation is granted per distribution by each site (site-module), so
# this role can invalidate list sites and nothing else. ListDistributions, which
# finds a site's distribution by alias, can't be scoped to a resource.
data "aws_iam_policy_document" "cloudfront" {
  statement {
    actions   = ["cloudfront:ListDistributions"]
    resources = ["*"]
  }
}

resource "aws_iam_policy" "cloudfront" {
  name   = "list-of-lists.cloudfront"
  policy = data.aws_iam_policy_document.cloudfront.json
}

resource "aws_iam_role_policy_attachment" "cloudfront" {
  role       = module.lambda.role_name
  policy_arn = aws_iam_policy.cloudfront.arn
}

resource "aws_s3_bucket_notification" "notification" {
  bucket = aws_s3_bucket.generator.id

  lambda_function {
    lambda_function_arn = module.lambda.function_arn
    events              = ["s3:ObjectCreated:*"]
  }
}

resource "aws_lambda_permission" "allow_bucket" {
  statement_id  = "list-of-lists-allow-exec-from-s3"
  action        = "lambda:InvokeFunction"
  function_name = module.lambda.function_name
  principal     = "s3.amazonaws.com"
  source_arn    = aws_s3_bucket.generator.arn
}

module "lambda" {
  source = "git::https://github.com/jluszcz/lambda-utils.git?ref=v1.3.0"

  name              = "list-of-lists"
  description       = "Generate list-of-lists sites"
  github_repository = "jluszcz/ListOfLists-rs"
  timeout           = 30

  environment = {
    LOL_GENERATOR_BUCKET = aws_s3_bucket.generator.bucket
  }
}

moved {
  from = aws_lambda_function.lambda
  to   = module.lambda.aws_lambda_function.this
}

moved {
  from = aws_cloudwatch_log_group.lambda
  to   = module.lambda.aws_cloudwatch_log_group.this
}

moved {
  from = aws_iam_role.lambda
  to   = module.lambda.aws_iam_role.lambda
}

moved {
  from = aws_iam_role_policy_attachment.basic_execution_role_attachment
  to   = module.lambda.aws_iam_role_policy_attachment.basic_execution
}

moved {
  from = aws_iam_policy.github_deploy
  to   = module.lambda.aws_iam_policy.github_deploy
}

moved {
  from = aws_iam_role.github_deploy
  to   = module.lambda.aws_iam_role.github_deploy
}

moved {
  from = aws_iam_role_policy_attachment.github_deploy
  to   = module.lambda.aws_iam_role_policy_attachment.github_deploy
}

# GitHub Actions: upload index.template

data "aws_iam_policy_document" "github_update_template" {
  statement {
    actions   = ["s3:PutObject"]
    resources = ["${aws_s3_bucket.generator.arn}/index.template"]
  }
}

resource "aws_iam_policy" "github_update_template" {
  name   = "list-of-lists.github-update"
  policy = data.aws_iam_policy_document.github_update_template.json
}

resource "aws_iam_role" "github_update_template" {
  name = "list-of-lists.github-update"

  assume_role_policy = jsonencode({
    Version = "2012-10-17",
    Statement = [
      {
        Effect = "Allow",
        Principal = {
          Federated = data.aws_iam_openid_connect_provider.github.arn
        },
        Action = "sts:AssumeRoleWithWebIdentity",
        Condition = {
          # Pinned to main, like lambda-utils' deploy role: update-index-template.yml
          # runs only on pushes there, and any other branch could otherwise
          # re-render every site.
          StringEquals = {
            "token.actions.githubusercontent.com:aud" : "sts.amazonaws.com"
            "token.actions.githubusercontent.com:sub" : "repo:jluszcz/ListOfLists-rs:ref:refs/heads/main"
          }
        }
      }
    ]
  })
}

resource "aws_iam_role_policy_attachment" "github_update_template" {
  role       = aws_iam_role.github_update_template.name
  policy_arn = aws_iam_policy.github_update_template.arn
}
