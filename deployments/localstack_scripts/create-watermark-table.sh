#!/bin/bash

# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Script run by localstack at startup to create the signer's watermark table.
#
# Copy of `deployments/localstack_scripts/create-watermark-table.sh` from the
# nitro-enclave-signer repository, at commit e0960b1, minus
# `--deletion-protection-enabled` (the container here is disposable).

set -euo pipefail

export AWS_ACCESS_KEY_ID=foo
export AWS_SECRET_ACCESS_KEY=bar
export AWS_DEFAULT_REGION=us-east-1
export AWS_ENDPOINT_URL=http://${LOCALSTACK_HOST}:${LOCALSTACK_PORT}

table_name="watermarks"

if aws dynamodb describe-table --table-name "${table_name}" > /dev/null 2>&1; then
    echo "Watermark table already exists"
    exit 0
fi

echo "Creating watermark table..."
aws dynamodb create-table \
    --table-name "${table_name}" \
    --attribute-definitions \
        AttributeName=validator_id,AttributeType=S \
        AttributeName=namespace,AttributeType=S \
    --key-schema \
        AttributeName=validator_id,KeyType=HASH \
        AttributeName=namespace,KeyType=RANGE \
    --billing-mode PAY_PER_REQUEST

aws dynamodb wait table-exists --table-name "${table_name}"
echo "Watermark table is ready"
