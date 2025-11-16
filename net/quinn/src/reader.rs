// Copyright (C) 2025, Asymptotic Inc.
//      Author: Sanchayan Maity <sanchayan@asymptotic.io>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// Adapted from
// https://github.com/englishm/moq-rs/blob/main/moq-transport/src/session/reader.rs

#![allow(dead_code)]
use anyhow::Result;
use bytes::{Buf, Bytes, BytesMut};
use moq_transport::coding::{Decode, DecodeError};
use std::{cmp, io};
use tokio::io::AsyncReadExt;
use web_transport_quinn::RecvStream;

pub struct Reader {
    stream: RecvStream,
    buffer: BytesMut,
}

impl Reader {
    pub fn new(stream: RecvStream) -> Self {
        Self {
            stream,
            buffer: Default::default(),
        }
    }

    pub async fn decode<T: Decode>(&mut self) -> Result<Option<T>> {
        loop {
            let mut cursor = io::Cursor::new(&self.buffer);

            let required = match T::decode(&mut cursor) {
                Ok(msg) => {
                    self.buffer.advance(cursor.position() as usize);
                    return Ok(Some(msg));
                }
                Err(DecodeError::More(required)) => self.buffer.len() + required,
                Err(err) => return Err(err.into()),
            };

            loop {
                match self.read_chunk(1024usize).await {
                    Ok(Some(bytes)) => self.buffer.extend_from_slice(&bytes),
                    Ok(None) => break,
                    Err(e) => {
                        // We do not want to raise an error if session was closed
                        if e.to_string().contains("connection error: closed") {
                            return Ok(None);
                        }
                        return Err(e);
                    }
                }

                if self.buffer.len() >= required {
                    break;
                }
            }
        }
    }

    async fn read_chunk(&mut self, max: usize) -> Result<Option<Bytes>> {
        if !self.buffer.is_empty() {
            let size = cmp::min(max, self.buffer.len());
            let data = self.buffer.split_to(size).freeze();
            return Ok(Some(data));
        }

        let res = self.stream.read_chunk(max, true).await?;
        if res.is_none() {
            return Ok(None);
        };

        Ok(Some(res.unwrap().bytes))
    }

    pub async fn done(&mut self) -> Result<bool> {
        if !self.buffer.is_empty() {
            return Ok(false);
        }

        Ok(self.stream.read(&mut self.buffer).await?.is_none())
    }
}
