// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::*;

use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wiremock::MockServer;

#[tokio::test]
async fn run_returns_when_cancelled() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let h = harness(&server, test_config()).await;

    let cancel = CancellationToken::new();
    let handle = tokio::spawn(h.sender.run(cancel.clone()));

    cancel.cancel();

    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the sender stops promptly on cancellation")
        .expect("the task does not panic");
}
