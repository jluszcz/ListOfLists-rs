# Reusable per-site module. Each site is a tiny root module under sites/<site_url>/ that
# provides the backend + provider configuration and calls this module. Backend and provider
# blocks intentionally live in the root modules, not here.

terraform {
  required_providers {
    aws = {
      source                = "hashicorp/aws"
      version               = ">= 6.37.0"
      configuration_aliases = [aws.us_east_1]
    }
  }
}

variable "site_url" {}

variable "site_name" {}

variable "github_org" {}

variable "github_repo" {}

variable "aws_region" {
  type    = string
  default = "us-east-2"
}

data "aws_caller_identity" "current" {}

data "aws_iam_openid_connect_provider" "github" {
  url = "https://token.actions.githubusercontent.com"
}

data "aws_s3_bucket" "generator" {
  bucket = format("list-of-lists-%s-%s-an", data.aws_caller_identity.current.account_id, var.aws_region)
}

# Site bucket

resource "aws_s3_bucket" "site" {
  bucket = var.site_url
}

resource "aws_s3_bucket_public_access_block" "site" {
  bucket = aws_s3_bucket.site.id

  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

data "aws_iam_policy_document" "site" {
  statement {
    actions   = ["s3:GetObject"]
    resources = ["${aws_s3_bucket.site.arn}/*"]

    principals {
      type        = "Service"
      identifiers = ["cloudfront.amazonaws.com"]
    }

    condition {
      test     = "StringEquals"
      variable = "AWS:SourceArn"

      values = [aws_cloudfront_distribution.site.arn]
    }
  }

  # Without this, S3 answers a request for a missing key with 403 rather than 404. It
  # doesn't expose a listing: the default root object answers "/", and the cache policy
  # drops the query strings that S3's list API needs.
  statement {
    actions   = ["s3:ListBucket"]
    resources = [aws_s3_bucket.site.arn]

    principals {
      type        = "Service"
      identifiers = ["cloudfront.amazonaws.com"]
    }

    condition {
      test     = "StringEquals"
      variable = "AWS:SourceArn"

      values = [aws_cloudfront_distribution.site.arn]
    }
  }
}

resource "aws_s3_bucket_policy" "site" {
  bucket = aws_s3_bucket.site.id
  policy = data.aws_iam_policy_document.site.json
}

locals {
  images_dir = "${path.module}/../buckets/${var.site_url}/images"
}

# Favicons are cached as immutable, so a new icon needs a new filename. Every favicon*.ico is
# uploaded so the old and new names coexist while cached pages still point at the old one.
resource "aws_s3_object" "favicon" {
  for_each = fileset(local.images_dir, "favicon*.ico")

  bucket        = aws_s3_bucket.site.id
  key           = "images/${each.value}"
  source        = "${local.images_dir}/${each.value}"
  etag          = filemd5("${local.images_dir}/${each.value}")
  content_type  = "image/x-icon"
  cache_control = "public, max-age=31536000, immutable"
}

# Without this, the count-to-for_each switch plans a destroy and a create of the same S3 key,
# and the destroy can land last.
moved {
  from = aws_s3_object.favicon[0]
  to   = aws_s3_object.favicon["favicon.ico"]
}

# TLS certificate (must be in us-east-1 for CloudFront)

resource "aws_acm_certificate" "cert" {
  provider                  = aws.us_east_1
  domain_name               = var.site_url
  subject_alternative_names = ["www.${var.site_url}"]
  validation_method         = "DNS"
}

resource "aws_acm_certificate_validation" "cert" {
  provider                = aws.us_east_1
  certificate_arn         = aws_acm_certificate.cert.arn
  validation_record_fqdns = [for record in aws_route53_record.cert_validation : record.fqdn]
}

# Route53

resource "aws_route53_zone" "zone" {
  name    = var.site_url
  comment = "${var.site_url} Hosted Zone"
}

resource "aws_route53_record" "cert_validation" {
  for_each = {
    for dvo in aws_acm_certificate.cert.domain_validation_options : dvo.domain_name => {
      name   = dvo.resource_record_name
      record = dvo.resource_record_value
      type   = dvo.resource_record_type
    }
  }

  allow_overwrite = true
  name            = each.value.name
  type            = each.value.type
  zone_id         = aws_route53_zone.zone.id
  records         = [each.value.record]
  ttl             = 60
}

resource "aws_route53_record" "record" {
  zone_id         = aws_route53_zone.zone.zone_id
  name            = var.site_url
  type            = "A"
  allow_overwrite = true

  alias {
    name                   = aws_cloudfront_distribution.site.domain_name
    zone_id                = aws_cloudfront_distribution.site.hosted_zone_id
    evaluate_target_health = false
  }
}

resource "aws_route53_record" "record_ipv6" {
  zone_id         = aws_route53_zone.zone.zone_id
  name            = var.site_url
  type            = "AAAA"
  allow_overwrite = true

  alias {
    name                   = aws_cloudfront_distribution.site.domain_name
    zone_id                = aws_cloudfront_distribution.site.hosted_zone_id
    evaluate_target_health = false
  }
}

resource "aws_route53_record" "record_www" {
  zone_id         = aws_route53_zone.zone.zone_id
  name            = "www.${var.site_url}"
  type            = "A"
  allow_overwrite = true

  alias {
    name                   = aws_cloudfront_distribution.site.domain_name
    zone_id                = aws_cloudfront_distribution.site.hosted_zone_id
    evaluate_target_health = false
  }
}

resource "aws_route53_record" "record_www_ipv6" {
  zone_id         = aws_route53_zone.zone.zone_id
  name            = "www.${var.site_url}"
  type            = "AAAA"
  allow_overwrite = true

  alias {
    name                   = aws_cloudfront_distribution.site.domain_name
    zone_id                = aws_cloudfront_distribution.site.hosted_zone_id
    evaluate_target_health = false
  }
}

# CloudFront

resource "aws_cloudfront_origin_access_control" "site_distribution_oac" {
  name                              = var.site_name
  description                       = "OAC for ${var.site_name}"
  origin_access_control_origin_type = "s3"
  signing_behavior                  = "always"
  signing_protocol                  = "sigv4"
}

# Caches Brotli and gzip variants, and takes each object's lifetime from its
# own Cache-Control, up to a year. The generator invalidates only /index.html,
# so replacing any other object, such as the favicon, needs an invalidation by hand.
data "aws_cloudfront_cache_policy" "caching_optimized" {
  name = "Managed-CachingOptimized"
}

resource "aws_cloudfront_response_headers_policy" "site" {
  name    = var.site_name
  comment = "Security headers for ${var.site_name}"

  security_headers_config {
    # Browsers remember this and refuse plain HTTP until it lapses, so max-age
    # is also how long a site would stay unreachable if it ever lost HTTPS.
    strict_transport_security {
      access_control_max_age_sec = 2592000 # 30 days
      override                   = true
    }

    content_type_options {
      override = true
    }

    referrer_policy {
      referrer_policy = "strict-origin-when-cross-origin"
      override        = true
    }
  }
}

resource "aws_cloudfront_distribution" "site" {
  origin {
    domain_name              = aws_s3_bucket.site.bucket_domain_name
    origin_id                = "site_bucket_origin"
    origin_access_control_id = aws_cloudfront_origin_access_control.site_distribution_oac.id
  }

  enabled             = true
  is_ipv6_enabled     = true
  http_version        = "http2and3"
  default_root_object = "index.html"

  aliases = ["www.${var.site_url}", var.site_url]

  default_cache_behavior {
    allowed_methods  = ["GET", "HEAD"]
    cached_methods   = ["GET", "HEAD"]
    target_origin_id = "site_bucket_origin"

    cache_policy_id            = data.aws_cloudfront_cache_policy.caching_optimized.id
    response_headers_policy_id = aws_cloudfront_response_headers_policy.site.id
    viewer_protocol_policy     = "redirect-to-https"
    compress                   = true
  }

  price_class = "PriceClass_All"

  restrictions {
    geo_restriction {
      restriction_type = "none"
    }
  }

  viewer_certificate {
    acm_certificate_arn      = aws_acm_certificate.cert.arn
    minimum_protocol_version = "TLSv1.2_2021"
    ssl_support_method       = "sni-only"
  }
}

# GitHub Actions: upload site JSON

data "aws_iam_policy_document" "github_update" {
  statement {
    actions   = ["s3:PutObject"]
    resources = ["${data.aws_s3_bucket.generator.arn}/${var.site_url}.json"]
  }
}

resource "aws_iam_policy" "github_update" {
  name   = "${var.site_name}.github-update"
  policy = data.aws_iam_policy_document.github_update.json
}

resource "aws_iam_role" "github_update" {
  name = "${var.site_name}.github-update"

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
          StringEquals = {
            "token.actions.githubusercontent.com:aud" : "sts.amazonaws.com"
            "token.actions.githubusercontent.com:sub" : "repo:${var.github_org}/${var.github_repo}:ref:refs/heads/main"
          }
        }
      }
    ]
  })
}

resource "aws_iam_role_policy_attachment" "github_update" {
  role       = aws_iam_role.github_update.name
  policy_arn = aws_iam_policy.github_update.arn
}

# Generator Lambda: invalidate this site's distribution

# Granted here rather than in shared/, which can't name the distributions, so
# the generator can invalidate list sites and nothing else in the account. Inline
# rather than an attached managed policy: a role holds at most 10 (20 with a
# quota increase) attachments, and every site adds one grant.
data "aws_iam_role" "generator" {
  name = "list-of-lists.lambda"
}

data "aws_iam_policy_document" "generator_invalidation" {
  statement {
    actions   = ["cloudfront:CreateInvalidation"]
    resources = [aws_cloudfront_distribution.site.arn]
  }
}

resource "aws_iam_role_policy" "generator_invalidation" {
  name   = "${var.site_name}.cloudfront-invalidation"
  role   = data.aws_iam_role.generator.name
  policy = data.aws_iam_policy_document.generator_invalidation.json
}
