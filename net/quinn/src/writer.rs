// Copyright (C) 2025, Asymptotic Inc.
//      Author: Sanchayan Maity <sanchayan@asymptotic.io>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// Adapted from
// https://github.com/englishm/moq-rs/blob/main/moq-transport/src/session/writer.rs

#![allow(dead_code)]
use anyhow::Result;
use bytes::{Buf, Bytes, BytesMut};
use moq_transport::coding::{Encode, EncodeError};
use std::{cmp, io};
use tokio::io::AsyncReadExt;
use web_transport_quinn::SendStream;

pub struct Writer {
    stream: SendStream,
    buffer: bytes::BytesMut,
}

impl Writer {
    pub fn new(stream: SendStream) -> Self {
        Self {
            stream,
            buffer: Default::default(),
        }
    }

    pub async fn encode<T: Encode>(&mut self, msg: &T) -> Result<()> {
        self.buffer.clear();
        msg.encode(&mut self.buffer)?;

        while !self.buffer.is_empty() {
            match self.stream.write(&self.buffer).await {
                Ok(size) => {
                    self.buffer.advance(size);
                }
                Err(_err) => {
                    break;
                }
            }
        }

        Ok(())
    }

    pub async fn write(&mut self, buf: &[u8]) -> Result<()> {
        let bytes = Bytes::copy_from_slice(buf);

        while bytes.has_remaining() {
            let size = self.stream.write(&bytes).await?;
            if size == 0 {
                return Err(EncodeError::More(bytes.remaining()).into());
            }
        }

        Ok(())
    }

    pub fn close(&mut self) {
        let _ = self.stream.finish();
        let _ = self.stream.reset(0u32);
    }
}
