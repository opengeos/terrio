/* SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
 * SPDX-License-Identifier: MIT
 */

#ifndef RTERRIO_ABI_H
#define RTERRIO_ABI_H

#include "terrio_abi.h"

typedef terrio_abi_v1_t rterrio_abi_v1_t;

static inline const rterrio_abi_v1_t* rterrio_abi_v1(void) {
  return terrio_abi_v1();
}

#endif /* RTERRIO_ABI_H */
