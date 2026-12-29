<?php

namespace Csilgen\Transport;

final class Datagrams
{
    public static function encode($method, $payload, $max = 1200)
    {
        $bytes = CBOR::encode(array('method' => $method, 'payload' => new Tag(24, CBOR::bytes($payload))));
        if (strlen($bytes) > $max) throw new \LengthException('datagram exceeds maximum size');
        return $bytes;
    }

    public static function decode($bytes)
    {
        $m = CBOR::decode($bytes);
        return array('method' => $m['method'], 'payload' => $m['payload']->value);
    }
}
